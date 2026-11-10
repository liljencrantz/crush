use crate::lang::errors::CrushResult;
use crate::lang::state::scope::Scope;
use crate::lang::value::Value;

pub fn declare(root: &Scope) -> CrushResult<()> {
    let root_clone = root.clone();
    let e = root.create_namespace(
        "constants",
        "Language constants.",
        None,
        Box::new(move |env| {
            env.declare("true", Value::Bool(true))?;
            env.declare("false", Value::Bool(false))?;
            env.declare("global", Value::Scope(root_clone.clone()))?;
            Ok(())
        }),
    )?;
    root.r#use(&e);
    Ok(())
}
