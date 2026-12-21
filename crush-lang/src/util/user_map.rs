use std::collections::HashMap;
use std::os::raw::c_char;
use std::sync::OnceLock;
use parking_lot::Mutex;

use crate::lang::errors::{CrushResult, data_error, error};
use nix::libc::passwd;
use nix::unistd::{User, getuid};
use std::ffi::CStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

static USER_MUTEX: Mutex<i32> = Mutex::new(0i32);

pub fn get_current_username() -> CrushResult<&'static str> {
    // User::from_uid (a thin, safe wrapper over getpwuid_r) looks up exactly the
    // current uid -- unlike create_user_map's sysinfo::Users::new_with_refreshed_list(),
    // this doesn't enumerate (and allocate a String for) every account on the system
    // just to throw away all but one. See home_dir_for_user's own doc comment for the
    // same reasoning applied to a different lookup.
    static CELL: OnceLock<CrushResult<String>> = OnceLock::new();
    let cu = CELL.get_or_init(|| match User::from_uid(getuid())? {
        Some(user) => Ok(user.name),
        None => error("Unknown user"),
    });
    match cu {
        Ok(s) => Ok(s.as_str()),
        Err(e) => data_error(e.message()),
    }
}

pub fn create_user_map() -> CrushResult<HashMap<sysinfo::Uid, String>> {
    let mut res = HashMap::new();
    for u in sysinfo::Users::new_with_refreshed_list().list() {
        res.insert(u.id().clone(), u.name().to_string());
    }
    Ok(res)
}

pub struct UserData {
    pub name: String,
    pub home: PathBuf,
    pub shell: PathBuf,
    pub information: String,
    pub uid: sysinfo::Uid,
    pub gid: sysinfo::Gid,
}

pub fn get_all_users() -> CrushResult<Vec<UserData>> {
    let _user_lock = USER_MUTEX.lock();
    let mut res = Vec::new();
    unsafe {
        nix::libc::setpwent();
        loop {
            let passwd = nix::libc::getpwent();
            if passwd.is_null() {
                break;
            }
            match UserData::new(&*passwd) {
                Ok(d) => res.push(d),
                Err(e) => return Err(e),
            }
        }
        nix::libc::endpwent();
    }
    Ok(res)
}

impl UserData {
    unsafe fn new(data: &passwd) -> CrushResult<UserData> {
        unsafe {
            Ok(UserData {
                name: cstring_tostring(data.pw_name)?,
                home: cstring_to_path(data.pw_dir),
                shell: cstring_to_path(data.pw_shell),
                information: cstring_tostring(data.pw_gecos)?,
                uid: sysinfo::Uid::try_from(data.pw_uid as usize)?,
                gid: sysinfo::Gid::try_from(data.pw_gid as usize)?,
            })
        }
    }

    fn from_nix_user(user: User) -> CrushResult<UserData> {
        Ok(UserData {
            name: user.name,
            home: user.dir,
            shell: user.shell,
            information: pua_escape::decode(user.gecos.as_bytes()).into_owned(),
            uid: sysinfo::Uid::try_from(user.uid.as_raw() as usize)?,
            gid: sysinfo::Gid::try_from(user.gid.as_raw() as usize)?,
        })
    }
}

/// Look up a single user by name, without `get_all_users`'s cost of building a full
/// `UserData` for every *other* account on the system just to throw it away -- see
/// `home_dir_for_user`'s own doc comment for the same reasoning applied to a
/// different lookup. This is also why this matters more than it might look: the
/// default interactive prompt (`set_default_prompt`) calls `$users.me`, which goes
/// through this function, on *every* prompt redraw -- not just once at startup.
/// `User::from_name` (a safe wrapper over `getpwnam_r`) does the equivalent of
/// `home_dir_for_user`'s raw `getpwent` loop internally, without another unsafe
/// block here.
pub fn get_user(input_name: &str) -> CrushResult<UserData> {
    match User::from_name(input_name)? {
        Some(user) => UserData::from_nix_user(user),
        None => error(format!("Unknown user {}", input_name)),
    }
}

/// Same as `get_user`, but by uid -- via `User::from_uid` (`getpwuid_r`) instead of
/// `User::from_name` (`getpwnam_r`). Lets a caller that already has the uid (e.g. the
/// `users.me` builtin, which has it from `getuid()`) skip `get_current_username`'s own
/// separate by-uid-then-by-name round trip and do a single passwd lookup instead.
pub fn get_user_by_uid(uid: nix::unistd::Uid) -> CrushResult<UserData> {
    match User::from_uid(uid)? {
        Some(user) => UserData::from_nix_user(user),
        None => error(format!("Unknown uid {}", uid)),
    }
}

/// Look up a single user's home directory by name, without `get_all_users`'s cost of
/// building a full `UserData` (four owned `String`s plus two `PathBuf`s, each requiring
/// an allocating UTF-8 conversion) for every *other* account on the system just to throw
/// it away -- on a machine with ~100 accounts (common on macOS, mostly system/service
/// ones), that's what made resolving a single `~` or `~user` this expensive. This stops
/// as soon as it finds a `pw_name` matching `target_name`, comparing the raw C string
/// directly instead of first converting every entry's name to an owned `String`.
///
/// Shares `USER_MUTEX` with `get_all_users` for the same reason that one takes it:
/// `setpwent()`/`getpwent()`/`endpwent()` share libc's non-reentrant, process-global
/// iteration state, so no two callers -- on any thread, through either function --
/// can safely interleave calls to any of them.
pub fn home_dir_for_user(target_name: &str) -> CrushResult<PathBuf> {
    let _user_lock = USER_MUTEX.lock();
    unsafe {
        nix::libc::setpwent();
        let result = loop {
            let passwd = nix::libc::getpwent();
            if passwd.is_null() {
                break error(format!("Unknown user {}", target_name));
            }
            let name = CStr::from_ptr((*passwd).pw_name);
            if name.to_bytes() == pua_escape::encode(target_name).as_ref() {
                break Ok(cstring_to_path((*passwd).pw_dir));
            }
        };
        nix::libc::endpwent();
        result
    }
}

pub fn create_group_map() -> CrushResult<HashMap<sysinfo::Gid, String>> {
    let mut res = HashMap::new();
    for g in sysinfo::Groups::new_with_refreshed_list().list() {
        res.insert(*g.id(), g.name().to_string());
    }
    Ok(res)
}

/// A C string's raw bytes as a path: a path needn't be valid UTF-8.
unsafe fn cstring_to_path(s: *const c_char) -> PathBuf {
    unsafe { PathBuf::from(std::ffi::OsStr::from_bytes(CStr::from_ptr(s).to_bytes())) }
}

unsafe fn cstring_tostring(s: *const c_char) -> CrushResult<String> {
    unsafe { Ok(pua_escape::decode(CStr::from_ptr(s).to_bytes()).into_owned()) }
}

pub fn get_uid(target_username: &str) -> CrushResult<Option<sysinfo::Uid>> {
    for u in sysinfo::Users::new_with_refreshed_list().list() {
        if u.name() == target_username {
            return Ok(Some(u.id().clone()));
        }
    }
    Ok(None)
}

pub fn get_gid(target_groupname: &str) -> CrushResult<Option<sysinfo::Gid>> {
    for g in sysinfo::Groups::new_with_refreshed_list().list() {
        if g.name() == target_groupname {
            return Ok(Some(*g.id()));
        }
    }
    Ok(None)
}
