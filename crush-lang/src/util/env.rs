use parking_lot::Mutex;
use crate::lang::errors::{command_error, CrushResult};

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn validate_name(name: &str) -> CrushResult<()> {
    if name == "" || name.contains('=') || name.contains('\0') {
        command_error("Invalid environment variable name")
    } else {
        Ok(())
    }
}

pub fn get(name: &str) -> CrushResult<String> {
    validate_name(name)?;

    let _lock = ENV_LOCK.lock();
    Ok(std::env::var(name)?)
}

pub fn set(name: &str, value: &str) -> CrushResult<()> {

    validate_name(name)?;

    if value.contains('\0') {
        return command_error("Invalid environment variable value");
    }

    let _lock = ENV_LOCK.lock();
    unsafe {
        std::env::set_var(name, value);
    }
    Ok(())
}

pub fn list() -> Vec<(String, String)> {
    let _lock = ENV_LOCK.lock();
    std::env::vars().collect()
}

pub fn unset(name: &str) -> CrushResult<()> {
    validate_name(name)?;
    let _lock = ENV_LOCK.lock();
    unsafe {
        std::env::remove_var(name);
    }
    Ok(())
}