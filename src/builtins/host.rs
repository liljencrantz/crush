use crate::lang::command::OutputType::Known;
use crate::lang::data::r#struct::Struct;
use crate::lang::data::table::ColumnType;
use crate::lang::errors::CrushResult;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::{lang::value::Value, lang::value::ValueType};
use chrono::Duration;
use nix::sys::signal;
use nix::unistd::Pid;
use signature::signature;
use std::str::FromStr;

#[signature(
    host.name,
    can_block = false,
    output = Known(ValueType::String),
    short = "name of this host")]
struct Name {}

fn name(context: CommandContext) -> CrushResult<()> {
    context.output.send(Value::from(
        nix::unistd::gethostname()?
            .to_str()
            .ok_or("Invalid hostname")?,
    ))
}

#[signature(
    host.uptime,
    can_block = false,
    output = Known(ValueType::Duration),
    short = "uptime of this host")]
struct Uptime {}

fn uptime(context: CommandContext) -> CrushResult<()> {
    context.output.send(Value::Duration(Duration::seconds(
        sysinfo::System::uptime() as i64,
    )))
}

static MEMORY_OUTPUT_TYPE: [ColumnType; 5] = [
    ColumnType::new("total", ValueType::Integer, "total amount of memory available to the host."),
    ColumnType::new("free", ValueType::Integer, "unused memory."),
    ColumnType::new("avail", ValueType::Integer, "available memory."),
    ColumnType::new("swap_total", ValueType::Integer, "total amount of swap available to the host."),
    ColumnType::new("swap_free", ValueType::Integer, "unused swap."),
];

#[signature(
    host.memory,
    can_block = false,
    output = Known(ValueType::struct_of(&MEMORY_OUTPUT_TYPE)),
    short = "Memory usage of this host.",
    long = "The output struct contains the following fields:",
    long = "* total, total amount of memory available to the host.",
    long = "* free, unused memory.",
    long = "* avail, available memory.",
    long = "* swap_total, total amount of swap available to the host.",
    long = "* swap_free, unused swap.",
)]
struct Memory {}

fn memory(context: CommandContext) -> CrushResult<()> {
    let sys = sysinfo::System::new_all();
    context.output.send(Value::Struct(Struct::new(
        vec![
            ("total", Value::from(sys.total_memory())),
            ("free", Value::from(sys.free_memory())),
            ("avail", Value::from(sys.available_memory())),
            ("swap_total", Value::from(sys.total_swap())),
            ("swap_free", Value::from(sys.free_swap())),
        ],
        None,
    )))
}

mod os {
    use super::*;

    #[signature(
        host.os.name,
        can_block = false,
        output = Known(ValueType::String),
        short = "name of the operating system")]
    pub struct Name {}

    fn name(context: CommandContext) -> CrushResult<()> {
        context.output.send(Value::from(std::env::consts::OS))
    }

    #[signature(
        host.os.version,
        can_block = false,
        output = Known(ValueType::String),
        short = "Version of the operating system kernel."
    )]
    pub struct Version {}

    fn version(context: CommandContext) -> CrushResult<()> {
        context.output.send(Value::from(
            sysinfo::System::os_version().ok_or("Unknown OS version")?,
        ))
    }
}

mod cpu {
    use super::*;

    #[signature(
        host.cpu.count,
        can_block = false,
        output = Known(ValueType::Integer),
        short = "number of CPU cores")]
    pub struct Count {}

    fn count(context: CommandContext) -> CrushResult<()> {
        let sys = sysinfo::System::new_all();
        context.output.send(Value::from(sys.cpus().len()))
    }

    #[signature(
        host.cpu.arch,
        can_block = false,
        output = Known(ValueType::String),
        short = "the name of the CPU architecture")]
    pub struct Arch {}

    fn arch(context: CommandContext) -> CrushResult<()> {
        context
            .output
            .send(Value::from(sysinfo::System::cpu_arch()))
    }

    static LOAD_OUTPUT_TYPE: [ColumnType; 3] = [
        ColumnType::new("one", ValueType::Float, "the load average over the last minute."),
        ColumnType::new("five", ValueType::Float, "the load average over the last five minutes."),
        ColumnType::new("fifteen", ValueType::Float, "the load average over the last fifteen minutes."),
    ];

    #[signature(
        host.cpu.load,
        can_block = false,
        output = Known(ValueType::struct_of(&LOAD_OUTPUT_TYPE)),
        short = "current CPU load")]
    pub struct Load {}

    fn load(context: CommandContext) -> CrushResult<()> {
        let load = sysinfo::System::load_average();
        context.output.send(Value::Struct(Struct::new(
            vec![
                ("one", Value::Float(load.one)),
                ("five", Value::Float(load.five)),
                ("fifteen", Value::Float(load.fifteen)),
            ],
            None,
        )))
    }
}

#[signature(
    host.signal,
    can_block = false,
    short = "Send a signal to a set of processes.",
    output = Known(ValueType::Empty),
    long = "The set of existing signals is platform dependent, but common signals
    include SIGHUP, SIGINT, SIGQUIT, SIGILL, SIGTRAP, SIGABRT, SIGBUS, SIGFPE,
    SIGKILL, SIGUSR1, SIGSEGV, SIGUSR2, SIGPIPE, SIGALRM, SIGTERM, SIGCHLD,
    SIGCONT and SIGWINCH.",
    example = "# Create a `killall` command that kills any process whose name matches the specified pattern",
    example = "# The pattern can be a an exact string, a wildcard, or a regex",
    example = "$killall := { |$victim| $host.signal @$($host.procs|where {($name =~ $victim)}|select pid | $list.collect) signal=SIGKILL}",
    example = "# Kill all crush commands",
    example = "killall ^(crush)",
)]
struct Signal {
    #[unnamed("id of a process to signal")]
    #[description("the id of the process to send to.")]
    pid: Vec<i128>,
    #[default("SIGTERM")]
    #[description("the name of the signal to send.")]
    signal: String,
}

fn signal(mut context: CommandContext) -> CrushResult<()> {
    let sig = Signal::parse(context.remove_arguments(), &context.global_state.printer())?;
    for pid in sig.pid {
        signal::kill(
            Pid::from_raw(pid as i32),
            signal::Signal::from_str(&sig.signal)?,
        )?;
    }
    context.output.empty()
}

static OS_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "name" => Entry::Value(|| Ok(Value::Command(os::Name::create_command()))),
    "version" => Entry::Value(|| Ok(Value::Command(os::Version::create_command()))),
};

static CPU_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "arch" => Entry::Value(|| Ok(Value::Command(cpu::Arch::create_command()))),
    "count" => Entry::Value(|| Ok(Value::Command(cpu::Count::create_command()))),
    "load" => Entry::Value(|| Ok(Value::Command(cpu::Load::create_command()))),
};

static HOST_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "memory" => Entry::Value(|| Ok(Value::Command(Memory::create_command()))),
    "name" => Entry::Value(|| Ok(Value::Command(Name::create_command()))),
    "uptime" => Entry::Value(|| Ok(Value::Command(Uptime::create_command()))),
    "signal" => Entry::Value(|| Ok(Value::Command(Signal::create_command()))),
    "os" => Entry::Namespace {
        description: "Metadata about the operating system this host is running.",
        long_help: "",
        table: &OS_COMMANDS,
    },
    "cpu" => Entry::Namespace {
        description: "Metadata about the CPUs of this host.",
        long_help: "",
        table: &CPU_COMMANDS,
    },
};

pub fn declare(root: &Scope) -> CrushResult<()> {
    root.create_lazy_namespace(
        "host",
        "Information about the host this crush session is running on.",
        Some(
            "Information about the machine this Crush session is running on: memory, \
             battery, uptime, process and thread tables, and (nested further) `$host.os` and \
             `$host.cpu` for operating-system and CPU-specific metadata. Contrast with \
             `crush`, which is about the Crush process itself, not the machine underneath it."
                .into(),
        ),
        &HOST_COMMANDS,
    )?;
    Ok(())
}
