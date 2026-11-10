//! Keeps the Mac awake while Navarch runs, as Amphetamine does: an IOKit power assertion against idle
//! system sleep (`PreventUserIdleSystemSleep`, what `caffeinate -i` takes). The screen still turns off
//! and closing the lid still sleeps the Mac, but sessions keep working and stay reachable remotely.
//! Off until turned on with the status bar's coffee cup, as Amphetamine starts; the choice outlasts a
//! restart (`keep_awake` in the settings table). macOS drops the assertion when the process exits, however it exits.
//! `pmset -g assertions` lists it under the process with its name.

use crate::db::{self, Res};
use std::sync::Mutex;

const SETTING_KEY: &str = "keep_awake";

/// The saved choice: off until turned on.
pub fn load(c: &rusqlite::Connection) -> Res<bool> {
    Ok(db::get_setting(c, SETTING_KEY)?.as_deref() == Some("true"))
}

pub fn save(c: &rusqlite::Connection, on: bool) -> Res<()> {
    db::set_setting(c, SETTING_KEY, if on { "true" } else { "false" })
}

/// The held assertion's id, or None while the Mac may sleep.
pub struct KeepAwake {
    name: String,
    id: Mutex<Option<u32>>,
}

impl KeepAwake {
    /// `name` is what `pmset -g assertions` shows for it.
    pub fn new(name: String) -> Self {
        Self { name, id: Mutex::new(None) }
    }

    pub fn on(&self) -> bool {
        self.id.lock().is_ok_and(|id| id.is_some())
    }

    /// Takes or releases the assertion; a second take or release is a no-op. Returns the new state.
    pub fn set(&self, on: bool) -> Result<bool, String> {
        let mut id = self.id.lock().map_err(|_| "keep-awake lock poisoned".to_string())?;
        match (on, *id) {
            (true, None) => *id = Some(sys::hold(&self.name)?),
            (false, Some(held)) => {
                sys::release(held);
                *id = None;
            }
            _ => {}
        }
        Ok(id.is_some())
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        let _ = self.set(false);
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use std::ffi::{c_char, c_void, CString};

    type CFStringRef = *const c_void;
    const CF_UTF8: u32 = 0x0800_0100; // kCFStringEncodingUTF8
    const LEVEL_ON: u32 = 255; // kIOPMAssertionLevelOn

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithCString(alloc: *const c_void, s: *const c_char, encoding: u32) -> CFStringRef;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOPMAssertionCreateWithName(kind: CFStringRef, level: u32, name: CFStringRef, id: *mut u32) -> i32;
        fn IOPMAssertionRelease(id: u32) -> i32;
    }

    /// An owned CFString, released on drop.
    struct CfStr(CFStringRef);

    impl CfStr {
        fn new(s: &str) -> Result<Self, String> {
            let c = CString::new(s).map_err(|e| e.to_string())?;
            let r = unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), CF_UTF8) };
            if r.is_null() {
                return Err("CFStringCreateWithCString failed".into());
            }
            Ok(Self(r))
        }
    }

    impl Drop for CfStr {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0) }
        }
    }

    pub fn hold(name: &str) -> Result<u32, String> {
        let kind = CfStr::new("PreventUserIdleSystemSleep")?;
        let name = CfStr::new(name)?;
        let mut id = 0u32;
        let rc = unsafe { IOPMAssertionCreateWithName(kind.0, LEVEL_ON, name.0, &mut id) };
        if rc != 0 {
            return Err(format!("IOPMAssertionCreateWithName failed ({rc:#x})"));
        }
        Ok(id)
    }

    pub fn release(id: u32) {
        let rc = unsafe { IOPMAssertionRelease(id) };
        if rc != 0 {
            eprintln!("keep awake: IOPMAssertionRelease failed ({rc:#x})");
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod sys {
    pub fn hold(_name: &str) -> Result<u32, String> {
        Err("Keeping the computer awake works only on macOS".into())
    }

    pub fn release(_id: u32) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_until_turned_on() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        db::migrate(&c).unwrap();
        assert!(!load(&c).unwrap());
        save(&c, true).unwrap();
        assert!(load(&c).unwrap());
        save(&c, false).unwrap();
        assert!(!load(&c).unwrap());
    }

    /// Takes a real assertion for a moment and checks macOS lists it under this process.
    #[cfg(target_os = "macos")]
    #[test]
    fn holds_and_releases() {
        let name = format!("Navarch test {}", std::process::id());
        let listed = || {
            let out = std::process::Command::new("pmset").args(["-g", "assertions"]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).contains(&name)
        };
        let k = KeepAwake::new(name.clone());
        assert!(!k.on());
        assert_eq!(k.set(true), Ok(true));
        assert_eq!(k.set(true), Ok(true));
        assert!(k.on());
        assert!(listed());
        assert_eq!(k.set(false), Ok(false));
        assert_eq!(k.set(false), Ok(false));
        assert!(!listed());
    }
}
