//! Announces Ferry on the local network (_ferry._tcp), so the iPhone app finds the PC by itself.
//!
//! When Apple's Bonjour service is installed (it comes with iTunes and Apple's other Windows
//! software), it holds the mDNS port on each network adapter and only it hears the phone's
//! questions, so Ferry registers through it (dnssd.dll), as Apple's own apps do. Without it,
//! Ferry answers by itself with a built-in responder.

use std::ffi::{c_char, c_void, CString};

use mdns_sd::{ServiceDaemon, ServiceInfo};

type DnsServiceRef = *mut c_void;
type RegisterFn = unsafe extern "system" fn(
    *mut DnsServiceRef,
    u32,
    u32,
    *const c_char,
    *const c_char,
    *const c_char,
    *const c_char,
    u16,
    u16,
    *const c_void,
    *const c_void,
    *mut c_void,
) -> i32;
type DeallocateFn = unsafe extern "system" fn(DnsServiceRef);

pub enum Announcer {
    Bonjour { service: DnsServiceRef, deallocate: DeallocateFn },
    Builtin(ServiceDaemon),
}

// the service reference is only used to stop the announcement, from whichever thread stops Ferry
unsafe impl Send for Announcer {}

impl Announcer {
    pub fn start(name: &str, port: u16, version: i64) -> Option<Announcer> {
        let name: String = name.chars().take(63).collect();
        match bonjour(&name, port, version) {
            Ok(Some(a)) => {
                log::info!("announced on the network through Bonjour");
                return Some(a);
            }
            Ok(None) => {}
            Err(e) => log::warn!("Bonjour wouldn't announce Ferry ({e}); answering by itself instead"),
        }
        match builtin(&name, port, version) {
            Ok(d) => {
                log::info!("announced on the network");
                Some(Announcer::Builtin(d))
            }
            Err(e) => {
                log::warn!("couldn't announce Ferry on the network ({e}); the app will need the PC's address typed in");
                None
            }
        }
    }

    pub fn stop(self) {
        match self {
            Announcer::Bonjour { service, deallocate } => unsafe { deallocate(service) },
            Announcer::Builtin(d) => {
                let _ = d.shutdown();
            }
        }
    }
}

/// Registers through Apple's Bonjour; Ok(None) when it isn't installed.
fn bonjour(name: &str, port: u16, version: i64) -> Result<Option<Announcer>, String> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    let dll: Vec<u16> = "dnssd.dll\0".encode_utf16().collect();
    unsafe {
        let module = LoadLibraryW(dll.as_ptr());
        if module.is_null() {
            return Ok(None);
        }
        let (Some(register), Some(deallocate)) = (
            GetProcAddress(module, b"DNSServiceRegister\0".as_ptr()),
            GetProcAddress(module, b"DNSServiceRefDeallocate\0".as_ptr()),
        ) else {
            return Ok(None);
        };
        let register: RegisterFn = std::mem::transmute(register);
        let deallocate: DeallocateFn = std::mem::transmute(deallocate);
        let entry = format!("version={version}");
        let mut txt = vec![entry.len() as u8];
        txt.extend_from_slice(entry.as_bytes());
        let name = CString::new(name).map_err(|e| e.to_string())?;
        let kind = CString::new("_ferry._tcp").unwrap();
        let mut service: DnsServiceRef = std::ptr::null_mut();
        let err = register(
            &mut service,
            0,
            0,
            name.as_ptr(),
            kind.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            port.to_be(),
            txt.len() as u16,
            txt.as_ptr() as *const c_void,
            std::ptr::null(),
            std::ptr::null_mut(),
        );
        if err != 0 {
            // -65563: installed but the Bonjour service isn't running
            return Err(format!("error {err}"));
        }
        Ok(Some(Announcer::Bonjour { service, deallocate }))
    }
}

fn builtin(name: &str, port: u16, version: i64) -> Result<ServiceDaemon, mdns_sd::Error> {
    let daemon = ServiceDaemon::new()?;
    let host = format!("{}.local.", name.replace(' ', "-"));
    let version = version.to_string();
    let info = ServiceInfo::new("_ferry._tcp.local.", name, &host, "", port, &[("version", version.as_str())][..])?
        .enable_addr_auto();
    daemon.register(info)?;
    Ok(daemon)
}
