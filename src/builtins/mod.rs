use crate::lang::errors::CrushResult;
use crate::lang::modules;
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::scope::Scope;

#[macro_use]
pub mod binary_op;

mod comp;
mod cond;
mod constants;
mod control;
mod crush;
#[cfg(target_os = "linux")]
mod dbus;
mod dns;
mod external_error;
mod fs;
mod groups;
mod grpc;
mod host;
mod io;
pub(crate) mod math;
mod pipe_binary_reader;
pub mod pty;
mod random;
mod remote;
mod stream;
#[cfg(target_os = "linux")]
mod systemd;
mod term;
pub mod types;
mod users;
mod var;
mod sockets;

pub fn declare(root: &Scope, global_state: &GlobalState) -> CrushResult<()> {
    comp::declare(root)?;
    cond::declare(root)?;
    constants::declare(root)?;
    control::declare(root)?;
    crush::declare(root)?;
    #[cfg(target_os = "linux")]
    dbus::declare(root)?;
    dns::declare(root)?;
    fs::declare(root)?;
    grpc::declare(root)?;
    groups::declare(root)?;
    host::declare(root)?;
    io::declare(root)?;
    math::declare(root)?;
    pty::declare(root)?;
    random::declare(root)?;
    remote::declare(root)?;
    stream::declare(root)?;
    #[cfg(target_os = "linux")]
    systemd::declare(root)?;
    term::declare(root)?;
    types::declare(root)?;
    users::declare(root)?;
    var::declare(root)?;
    sockets::declare(root)?;
    modules::declare(root, global_state)?;
    root.read_only();
    Ok(())
}
