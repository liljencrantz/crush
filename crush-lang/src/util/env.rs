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

/// Environment variable names and values are bytes to the OS; ones that aren't
/// valid UTF-8 become strings with raw bytes in them (see the `pua-escape` crate),
/// and are encoded back to the same bytes when set.
pub fn get(name: &str) -> CrushResult<String> {
    validate_name(name)?;

    let _lock = ENV_LOCK.lock();
    match std::env::var_os(pua_escape::to_os_str(name)) {
        Some(value) => Ok(pua_escape::from_os_string(value)),
        None => Err(std::env::VarError::NotPresent.into()),
    }
}

pub fn set(name: &str, value: &str) -> CrushResult<()> {

    validate_name(name)?;

    if value.contains('\0') {
        return command_error("Invalid environment variable value");
    }

    let _lock = ENV_LOCK.lock();
    unsafe {
        std::env::set_var(pua_escape::to_os_str(name), pua_escape::to_os_str(value));
    }
    Ok(())
}

pub fn list() -> Vec<(String, String)> {
    let _lock = ENV_LOCK.lock();
    std::env::vars_os()
        .map(|(k, v)| (pua_escape::from_os_string(k), pua_escape::from_os_string(v)))
        .collect()
}

pub fn unset(name: &str) -> CrushResult<()> {
    validate_name(name)?;
    let _lock = ENV_LOCK.lock();
    unsafe {
        std::env::remove_var(pua_escape::to_os_str(name));
    }
    Ok(())
}