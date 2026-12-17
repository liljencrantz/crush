use crate::data::table::ColumnFormat;
/**
A receiver of values that prints any values sent to it in a human readable format.
*/
use crate::lang::data::binary::BinaryReader;
use crate::lang::data::dict::DictReader;
use crate::lang::data::r#struct::Struct;
use crate::lang::data::table::ColumnType;
use crate::lang::data::table::Row;
use crate::lang::data::table::Table;
use crate::lang::data::table::TableReader;
use crate::lang::errors::CrushErrorType;
use crate::lang::pipe::{PrintProgress, TableInputStream, TableStreamReader, ValueSender, printer_pipe};
use crate::lang::printer::Printer;
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::handles::CommandHandle;
use crate::lang::threads::ThreadStore;
use crate::lang::value::Alignment;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use crate::state::global_state::FormatData;
use crate::util::hex::to_hex;
use chrono::Duration;
use std::sync::Arc;
use std::cmp::max;
use std::io::{BufReader, Read};
use std::thread;

/**
The main entrypoint for this module. Given a `Printer` and a `GlobalState` instance,
return a `ValueSender`. All values passed to the `ValueSender` will be formatted according
to the rules in `GlobalState::fromat_data()` and passed on to the `Printer`. Stream data will
be turned into pretty human readable tables.
*/
pub fn create_pretty_printer(printer: Printer, global_state: &GlobalState) -> ValueSender {
    let global_state = global_state.clone();
    let (o, i, progress) = printer_pipe();
    let printer_clone = global_state.printer().clone();
    let pp_global_state = global_state.clone();
    printer_clone.handle_error(
        thread::Builder::new()
            .name("output-formater".to_string())
            .spawn(move || {
                let mut pp = PrettyPrinter {
                    printer,
                    format_data: global_state.format_data(),
                    job: None,
                    global_state: pp_global_state,
                };
                while let Ok(val) = i.recv() {
                    // Reports the value printed even if printing it panics, so a
                    // sender waiting on `ValueSender::printed_signal` isn't left
                    // hanging.
                    struct Printed<'a>(&'a PrintProgress);
                    impl Drop for Printed<'_> {
                        fn drop(&mut self) {
                            self.0.note_printed();
                        }
                    }
                    let _printed = Printed(&progress);
                    pp.format_data = global_state.format_data();
                    pp.print_value(val, &ColumnFormat::None);
                }
            })
            .map_err(|e| e.into()),
    );
    o
}

trait Width {
    fn width(&self) -> usize;
}

impl Width for String {
    fn width(&self) -> usize {
        unicode_width::UnicodeWidthStr::width(self.as_str())
    }
}

impl Width for &str {
    fn width(&self) -> usize {
        unicode_width::UnicodeWidthStr::width(*self)
    }
}

#[derive(Clone)]
pub struct PrettyPrinter {
    printer: Printer,
    format_data: FormatData,
    // When set, a stream printed via `print_value` is spawned as a tracked thread
    // registered under this job (see `spawn_print`) instead of a bare, unjoined one --
    // see that method's doc comment for why this matters.
    job: Option<(ThreadStore, CommandHandle)>,
    // Used to call `notify_stream_done` once a `TableInputStream` handed to
    // `print_value` has been fully drained -- see `StreamId`'s own doc comment for
    // why `Job::eval` needs this notification (not polling thread liveness) to know
    // when it's actually safe to stop waiting on a bare top-level statement whose
    // result is such a stream.
    global_state: GlobalState,
}

fn is_printable(v: u8) -> bool {
    (v >= 0x20 && v <= 0x7e) || (v == 0x9) || (v == 0xa)
}

fn printable(v: u8) -> String {
    if is_printable(v) {
        (v as char).to_string()
    } else {
        " ".to_string()
    }
}

fn format_binary_chunk(c: &[u8]) -> String {
    let hex = c
        .iter()
        .map(|u| to_hex(*u))
        .collect::<Vec<String>>()
        .join("");
    let printable = c
        .iter()
        .map(|u| printable(*u))
        .collect::<Vec<String>>()
        .join("");
    return format!("{} {}{}", hex, " ".repeat(64 - hex.len()), printable);
}

pub fn format_buffer(buff: &[u8], complete: bool) -> String {
    let s = String::from_utf8(buff.to_vec());

    let mut res = if s.is_ok() && is_text(&buff) {
        s.unwrap()
    } else {
        let mut ss = String::new();
        let chunk_len = 32;
        for chunk in buff.chunks(chunk_len) {
            ss += "\n";
            ss += format_binary_chunk(chunk).as_str();
        }
        ss
    };

    if !complete {
        res += "\n<truncated>";
    }
    res
}

fn is_text(buff: &[u8]) -> bool {
    let mut c = 0;
    for v in buff {
        if is_printable(*v) {
            c += 1;
        }
    }
    (c as f64) / (buff.len() as f64) > 0.8
}

impl PrettyPrinter {
    /**
        Build a printer whose job is tracked: a stream value handed to `print_value` is
        printed on a thread registered under `command_handle`'s job (via `threads`)
        rather than an untracked one. Use this when the caller's own job needs to be
        able to wait for the stream to finish printing before considering itself done
        (see `Job::eval`) -- e.g. `echo`, so a foreground `zip ... | echo` finishes
        printing before the next top-level statement starts and races it on the shared
        `Printer` channel.
    */
    pub fn new_tracked(
        printer: Printer,
        format_data: FormatData,
        threads: ThreadStore,
        command_handle: CommandHandle,
        global_state: GlobalState,
    ) -> PrettyPrinter {
        PrettyPrinter {
            printer,
            format_data,
            job: Some((threads, command_handle)),
            global_state,
        }
    }

    /**
        Print a value that may take a while (a live/potentially infinite stream) on its
        own thread rather than blocking the calling thread -- a stream sourced from a
        background job (e.g. `seq | schedule {} | echo`) may trickle in at one row a
        second or never end at all, and the calling thread (e.g. one dispatching a
        backgrounded `&` job) must not be stuck waiting on it forever.

        When this printer was made with `new_tracked`, the thread is registered with
        `ThreadStore` under the owning job, so a caller that *does* need to wait for it
        (a foreground job, via `Job::eval`'s `join_job` call) still can; a caller that
        must not wait (a backgrounded job) simply never asks. When there's no job to
        register under (e.g. `create_pretty_printer`'s own standalone formatter, not
        tied to any one job), the thread is spawned bare, exactly as before.
    */
    fn spawn_print(&self, f: impl FnOnce() + Send + 'static) {
        match &self.job {
            Some((threads, command_handle)) => {
                self.printer.handle_error(
                    threads
                        .spawn("output-formater-stream", command_handle, move || {
                            f();
                            Ok(())
                        })
                        .map(|_| ()),
                );
            }
            None => {
                let t = thread::Builder::new()
                    .name("output-formater-stream".to_string())
                    .spawn(f);
                self.printer.handle_error(t.map_err(|e| e.into()));
            }
        }
    }

    pub fn print_value(&self, cell: Value, format: &ColumnFormat) {
        match cell {
            Value::TableInputStream(mut output) => {
                let local_pp = self.clone();
                let id = output.id();
                let global_state = self.global_state.clone();
                self.spawn_print(move || {
                    local_pp.print_table_stream(&mut output, 0);
                    global_state.notify_stream_done(id);
                });
            }
            Value::BinaryInputStream(mut b) => {
                let local_pp = self.clone();
                let id = b.id();
                let global_state = self.global_state.clone();
                self.spawn_print(move || {
                    local_pp.print_binary(b.as_mut(), 0);
                    global_state.notify_stream_done(id);
                });
            }
            Value::Table(rows) => self.print_table_stream(&mut TableReader::new(rows), 0),
            Value::Empty => {}
            Value::Struct(data) => self.print_struct(data, 0),
            Value::List(list) => {
                if list.len() < 8 {
                    self.printer.line(list.to_string().as_str())
                } else {
                    self.print_table_stream(list.stream().as_mut(), 0)
                }
            }
            Value::Dict(dict) => self.print_table_stream(&mut DictReader::new(dict), 0),
            _ => self.printer.line(
                cell.to_pretty_string(&self.format_data, format, false)
                    .as_str(),
            ),
        };
    }

    fn print_table_stream(&self, stream: &mut dyn TableStreamReader, indent: usize) {
        let mut data: Vec<Row> = Vec::new();
        let mut has_inner_table = false;

        for val in stream.types().iter() {
            match val.cell_type {
                ValueType::TableInputStream(_) => has_inner_table = true,
                ValueType::Table(_) => has_inner_table = true,
                _ => {}
            }
        }

        loop {
            let read_result = if !data.is_empty() {
                stream.read_timeout(Duration::milliseconds(100))
            } else {
                stream.read()
            };

            match read_result {
                Ok(r) => {
                    data.push(r);
                    if data.len() == self.printer.height() - 1 || has_inner_table {
                        self.print_partial_table_stream(
                            data,
                            stream.types(),
                            indent,
                            has_inner_table,
                        );
                        data = Vec::new();
                    }
                }
                Err(e) => match e.error_type() {
                    CrushErrorType::RecvTimeoutError(e) => {
                        if e.is_disconnected() {
                            break;
                        }
                        if !data.is_empty() {
                            self.print_partial_table_stream(
                                data,
                                stream.types(),
                                indent,
                                has_inner_table,
                            );
                            data = Vec::new();
                        }
                    }
                    _ => {
                        if e.is_disconnected() {
                            break;
                        } else {
                            self.printer.crush_error(e);
                        }
                    }
                },
            }
        }
        if !data.is_empty() {
            self.print_partial_table_stream(data, stream.types(), indent, has_inner_table);
        }
    }

    fn calculate_header_width(&self, w: &mut [usize], types: &[ColumnType]) {
        for (idx, val) in types.iter().enumerate() {
            w[idx] = max(w[idx], val.name().width());
        }
    }

    fn calculate_body_width(
        &self,
        w: &mut [usize],
        data: &[Row],
        col_count: usize,
        columns: &[ColumnType],
    ) {
        for r in data {
            for (idx, c) in r.cells().iter().enumerate() {
                if idx == col_count {
                    break;
                }
                let l = c
                    .to_pretty_string(&self.format_data, &columns[idx].format, true)
                    .width();
                w[idx] = max(w[idx], l);
            }
        }
    }

    fn print_header(&self, w: &[usize], types: &[ColumnType], indent: usize) {
        if types.is_empty() {
            return;
        }
        let mut header = " ".repeat(indent * 4);
        let last_idx = types.len() - 1;
        for (idx, val) in types.iter().enumerate() {
            let is_last = idx == last_idx;
            header += val.name().as_ref();
            if !is_last {
                header += &" ".repeat(w[idx] - val.name().width() + 1);
            }
        }
        self.printer.line(header.as_str())
    }

    fn print_row(
        &self,
        w: &[usize],
        mut r: Vec<Value>,
        indent: usize,
        rows: &mut Vec<Arc<Table>>,
        outputs: &mut Vec<Arc<TableInputStream>>,
        binaries: &mut Vec<Box<dyn BinaryReader>>,
        columns: &[ColumnType],
        col_count: usize,
    ) {
        if col_count == 0 {
            return;
        }
        let cell_len = r.len();
        let mut row = " ".repeat(indent * 4);
        let last_idx = col_count - 1;
        for (idx, c) in r.drain(..).enumerate() {
            if idx == col_count {
                break;
            }
            let formated_cell = c.to_pretty_string(&self.format_data, &columns[idx].format, true);
            let spaces = if idx == cell_len - 1 {
                "".to_string()
            } else {
                " ".repeat(w[idx] - formated_cell.width())
            };
            let is_last = idx == last_idx;
            match c.alignment() {
                Alignment::Right => {
                    row += &spaces;
                    row += &formated_cell;
                    if !is_last {
                        row += " ";
                    }
                }
                _ => {
                    row += &formated_cell;
                    if !is_last {
                        row += &spaces;
                        row += " ";
                    }
                }
            }

            match c {
                Value::Table(r) => rows.push(r),
                Value::TableInputStream(o) => outputs.push(o),
                Value::BinaryInputStream(b) => binaries.push(b),
                _ => {}
            }
        }
        self.printer.line(&row);
    }

    fn print_body(
        &self,
        w: &[usize],
        columns: &[ColumnType],
        data: Vec<Row>,
        indent: usize,
        last_separate: bool,
    ) {
        let col_count = w.len();
        for r in data.into_iter() {
            let mut rows = Vec::new();
            let mut outputs = Vec::new();
            let mut binaries = Vec::new();

            let mut r_vec = Vec::from(r);

            if last_separate {
                let last = r_vec.remove(r_vec.len() - 1);
                self.print_row(
                    w,
                    r_vec,
                    indent,
                    &mut rows,
                    &mut outputs,
                    &mut binaries,
                    columns,
                    col_count,
                );
                match last {
                    Value::Struct(s) => self.print_struct(s, indent + 1),
                    _ => panic!("Invalid data"),
                }
            } else {
                self.print_row(
                    w,
                    r_vec,
                    indent,
                    &mut rows,
                    &mut outputs,
                    &mut binaries,
                    columns,
                    col_count,
                );
            }

            for r in rows {
                self.print_table_stream(&mut TableReader::new(r), indent + 1);
            }
            for mut r in outputs {
                self.print_table_stream(&mut r, indent + 1);
            }
            for mut r in binaries {
                self.print_binary(r.as_mut(), indent + 1);
            }
        }
    }

    fn print_binary(&self, binary: &mut dyn BinaryReader, _indent: usize) {
        let mut reader = BufReader::new(binary);

        let buff_len = 128 * 1024;
        let mut buff = vec![0; buff_len];
        let mut complete = false;

        let mut used = 0;
        loop {
            match reader.read(&mut buff[used..buff_len]) {
                Ok(len) => {
                    if len == 0 {
                        complete = true;
                        break;
                    }
                    used += len;
                    if used == buff.len() {
                        break;
                    }
                }
                Err(e) => {
                    self.printer.error(e.to_string().as_str());
                    return;
                }
            }
        }
        self.printer
            .line(format_buffer(&buff[0..used], complete).as_str());
    }

    fn print_partial_table_stream(
        &self,
        data: Vec<Row>,
        types: &[ColumnType],
        indent: usize,
        has_table: bool,
    ) {
        if data.len() == 0 {
            return;
        }
        if types.len() == 1 && indent == 0 && !has_table {
            self.print_single_column_table(data, types)
        } else {
            let last_separate = types.len() > 0
                && indent == 0
                && !has_table
                && matches!(types[types.len() - 1].cell_type, ValueType::Struct(_));

            let types = if last_separate {
                &types[0..types.len() - 1]
            } else {
                types
            };

            let mut w = vec![0; types.len()];

            self.calculate_header_width(&mut w, types);
            self.calculate_body_width(&mut w, &data, types.len(), types);

            self.print_header(&w, types, indent);
            self.print_body(&w, types, data, indent, last_separate)
        }
    }

    fn print_struct(&self, s: Struct, indent: usize) {
        let mut data = s.map();
        if data.len() > 0 {
            let max_name_width = data.keys().map(|n| n.len()).max().unwrap();
            for (name, value) in data.drain() {
                let ss = value.to_pretty_string(&self.format_data, &ColumnFormat::None, false);
                if indent * 4 + max_name_width + ss.width() + 2 < self.printer.width() {
                    let mut line = " ".repeat(4 * indent);
                    line.push_str(&name);
                    line.push(':');
                    line.push_str(&" ".repeat(max_name_width - name.as_str().width() + 1));
                    line.push_str(&ss);
                    self.printer.line(&line);
                } else {
                    let mut line = " ".repeat(4 * indent);
                    line.push_str(&name);
                    line.push(':');
                    self.printer.line(&line);
                    self.print_struct_value(value, indent + 1);
                }
            }
        }
    }

    fn print_struct_value(&self, value: Value, indent: usize) {
        let ss = value.to_pretty_string(&self.format_data, &ColumnFormat::None, false);
        if ss.width() + 4 * indent < self.printer.width() {
            let mut line = " ".repeat(4 * indent);
            line.push_str(&ss);
            self.printer.line(&line);
        } else {
            match value {
                Value::Struct(s) => self.print_struct(s, indent),
                Value::TableInputStream(mut output) => self.print_table_stream(&mut output, indent),
                Value::Table(rows) => self.print_table_stream(&mut TableReader::new(rows), indent),
                Value::BinaryInputStream(mut b) => self.print_binary(b.as_mut(), indent),
                Value::List(list) => self.print_table_stream(list.stream().as_mut(), indent),
                _ => {
                    let mut line = " ".repeat(4 * indent);
                    line.push_str(&ss);
                    self.printer.line(&line);
                }
            }
        }
    }

    fn print_single_column_table(&self, data: Vec<Row>, types: &[ColumnType]) {
        self.printer.line(&types[0].name());
        let max_width = self.printer.width();
        let mut columns = 1;
        let mut widths = vec![];
        let mut items_per_column;
        let data = data
            .iter()
            .map(|s| s.cells()[0].to_pretty_string(&self.format_data, &types[0].format, true))
            .collect::<Vec<_>>();

        for cols in (2..50).rev() {
            items_per_column = (data.len() - 1) / cols + 1;
            let ww = data
                .chunks(items_per_column)
                .map(|el| el.iter().map(|v| v.len()).max().unwrap())
                .collect::<Vec<usize>>();
            let tot_width: usize = ww.iter().sum::<usize>() + ww.len() - 1;
            if tot_width <= max_width {
                columns = cols;
                widths = ww;
                break;
            }
        }

        let lines = (data.len() - 1) / columns + 1;
        for start_idx in 0..lines {
            let mut line = "".to_string();
            for (off, idx) in (start_idx..data.len()).step_by(lines).enumerate() {
                line += &data[idx];
                if off + 1 < widths.len() {
                    line += &" ".repeat(widths[off] - data[idx].width() + 1);
                }
            }
            self.printer.line(&line);
        }
    }
}
