use crate::lang::command::OutputType::Known;
use crate::lang::data::r#struct::Struct;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueType};
use crate::lang::{data::table::ColumnType, data::table::Row};
use signature::signature;
use std::ops::Add;

static LIST_OUTPUT_TYPE: [ColumnType; 2] = [
    ColumnType::new("name", ValueType::String, "the group's name."),
    ColumnType::new("gid", ValueType::Integer, "the group's id."),
];

#[signature(
    groups.list,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::table_input_stream(&LIST_OUTPUT_TYPE)),
    short = "List all groups on the system.",
)]
struct List {}

fn list(context: CommandContext) -> CrushResult<()> {
    let output = context.initialize_output(&LIST_OUTPUT_TYPE)?;
    let groups = sysinfo::Groups::new_with_refreshed_list();

    for g in groups.list() {
        output.send(Row::new(vec![
            Value::from(g.name()),
            Value::from(g.id().add(0)),
        ]))?;
    }
    Ok(())
}

#[signature(
    groups.__getitem__,
    can_block = false,
    output = Known(ValueType::struct_of(&LIST_OUTPUT_TYPE)),
    short = "Find a group by name.",
    example = "# Find the group staff",
    example = "groups[staff]",
)]
struct GetItem {
    #[description("the name of the group to find.")]
    name: String,
}

fn __getitem__(mut context: CommandContext) -> CrushResult<()> {
    let cfg: GetItem = GetItem::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.output.send(get_group_value(&cfg.name)?)
}

fn get_group_value(input_name: &str) -> CrushResult<Value> {
    let groups = sysinfo::Groups::new_with_refreshed_list();
    for g in groups.list() {
        if g.name() == input_name {
            return Ok(Value::Struct(Struct::new(
                vec![
                    ("name", Value::from(g.name())),
                    ("gid", Value::from(g.id().add(0))),
                ],
                None,
            )));
        }
    }
    command_error(format!("unknown group {}.", input_name))
}

static GROUPS_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "list" => Entry::Value(|| Ok(Value::Command(List::create_command()))),
    "__getitem__" => Entry::Value(|| Ok(Value::Command(GetItem::create_command()))),
};

pub fn declare(root: &Scope) -> CrushResult<()> {
    root.create_lazy_namespace(
        "groups",
        "User group commands.",
        Some(
            "Commands for querying user groups on this system -- `$groups.list` for every \
             group and its gid, and lookup by name via `groups[name]`. Sibling to `users`, \
             but for groups rather than individual accounts."
                .into(),
        ),
        &GROUPS_COMMANDS,
    )?;
    Ok(())
}
