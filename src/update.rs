//! Self-update from GitHub Releases, with no server of our own and no extra crates (Windows' own WinHTTP does the
//! networking, so it costs no memory when idle).
//!
//! On start-up hop asks GitHub for the latest release. If its tag is newer than this build, a small banner offers
//! Update / Later / Skip this version. Updating downloads `hop-windows-x64.exe`, checks it against the release's
//! `.sha256` file, renames the running exe aside, puts the new one in its place and starts it. Windows lets you
//! rename a running exe but not overwrite it, which is the whole trick.
//!
//! `HOP_UPDATE_API` replaces the releases URL (used to test against a local server).
use crate::core::media;
use crate::{post, App, State};
use slint::ComponentHandle;
use std::cell::RefCell;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Networking::WinHttp::*;

const REPO: &str = "tanqyry/hop";
const ASSET: &str = "hop-windows-x64.exe";

#[derive(Clone)]
pub struct Info { pub tag: String, pub exe_url: String, pub sha_url: Option<String> }

thread_local! { static PENDING: RefCell<Option<Info>> = const { RefCell::new(None) }; }

fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }

fn split_url(url: &str) -> Option<(bool, String, u16, String)> {
    let (secure, rest) = if let Some(r) = url.strip_prefix("https://") { (true, r) } else if let Some(r) = url.strip_prefix("http://") { (false, r) } else { return None };
    let (hostport, path) = match rest.find('/') { Some(i) => (&rest[..i], &rest[i..]), None => (rest, "/") };
    let (host, port) = match hostport.rsplit_once(':') { Some((h, p)) => (h, p.parse().ok()?), None => (hostport, if secure { 443 } else { 80 }) };
    Some((secure, host.to_string(), port, path.to_string()))
}

struct H(*mut core::ffi::c_void);
impl Drop for H { fn drop(&mut self) { if !self.0.is_null() { unsafe { WinHttpCloseHandle(self.0); } } } }

/// GET a URL (redirects followed), at most `limit` bytes
pub fn get(url: &str, limit: usize) -> Result<Vec<u8>, String> {
    let (secure, host, port, path) = split_url(url).ok_or("bad url")?;
    unsafe {
        let agent = wide("hop-updater");
        let ses = H(WinHttpOpen(agent.as_ptr(), 0, null(), null(), 0));
        if ses.0.is_null() { return Err("network unavailable".into()); }
        WinHttpSetTimeouts(ses.0, 10_000, 10_000, 20_000, 60_000);
        let whost = wide(&host);
        let con = H(WinHttpConnect(ses.0, whost.as_ptr(), port, 0));
        if con.0.is_null() { return Err("couldn't connect".into()); }
        let (verb, wpath) = (wide("GET"), wide(&path));
        let req = H(WinHttpOpenRequest(con.0, verb.as_ptr(), wpath.as_ptr(), null(), null(), null(), if secure { WINHTTP_FLAG_SECURE } else { 0 }));
        if req.0.is_null() { return Err("couldn't open request".into()); }
        let hdr = wide("Accept: application/vnd.github+json\r\n");
        if WinHttpSendRequest(req.0, hdr.as_ptr(), u32::MAX, null(), 0, 0, 0) == 0 { return Err("couldn't send request".into()); }
        if WinHttpReceiveResponse(req.0, null_mut()) == 0 { return Err("no response".into()); }
        let (mut status, mut len, mut idx) = (0u32, 4u32, 0u32);
        WinHttpQueryHeaders(req.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, null(), &mut status as *mut u32 as *mut _, &mut len, &mut idx);
        if status != 200 { return Err(format!("server answered {status}")); }
        let mut out = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut n = 0u32;
            if WinHttpReadData(req.0, buf.as_mut_ptr() as *mut _, buf.len() as u32, &mut n) == 0 { return Err("download interrupted".into()); }
            if n == 0 { break; }
            out.extend_from_slice(&buf[..n as usize]);
            if out.len() > limit { return Err("too large".into()); }
        }
        Ok(out)
    }
}

fn parse(v: &str) -> Vec<u32> { v.trim_start_matches(['v', 'V']).split(['.', '-', '+']).map_while(|p| p.parse().ok()).collect() }
pub fn newer(tag: &str, current: &str) -> bool { let (a, b) = (parse(tag), parse(current)); !a.is_empty() && a > b }

/// look for a newer release in the background; if there is one, show the banner
pub fn spawn_check(enabled: bool, skip: String) {
    // a previous update leaves the old exe next to the new one
    if let Ok(exe) = std::env::current_exe() {
        let old = format!("{}.old", exe.display());
        if std::path::Path::new(&old).exists() {
            // right after an update the old process may still be closing; keep trying for a few seconds
            std::thread::spawn(move || { for _ in 0..20 { if std::fs::remove_file(&old).is_ok() { break; } std::thread::sleep(std::time::Duration::from_millis(500)); } });
        }
    }
    if !enabled { return; }
    std::thread::spawn(move || {
        let api = std::env::var("HOP_UPDATE_API").unwrap_or_else(|_| format!("https://api.github.com/repos/{REPO}/releases/latest"));
        let Ok(body) = get(&api, 1 << 20) else { return };
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) else { return };
        let Some(tag) = v["tag_name"].as_str().map(String::from) else { return };
        if !newer(&tag, env!("CARGO_PKG_VERSION")) || tag == skip { return; }
        let asset = |name: &str| v["assets"].as_array().and_then(|a| a.iter().find(|x| x["name"] == name)).and_then(|x| x["browser_download_url"].as_str().map(String::from));
        let Some(exe_url) = asset(ASSET) else { return };
        let info = Info { tag: tag.clone(), exe_url, sha_url: asset(&format!("{ASSET}.sha256")) };
        post(move |ui, _| {
            PENDING.with(|p| *p.borrow_mut() = Some(info));
            ui.set_update_busy(false);
            ui.set_update_text(format!("hop {} is available", tag.trim_start_matches(['v', 'V'])).into());
        });
    });
}

/// 0 update now, 1 later, 2 skip this version
pub fn action(ui: &App, st: &mut State, which: i32) {
    let Some(info) = PENDING.with(|p| p.borrow().clone()) else { ui.set_update_text(Default::default()); return };
    match which {
        1 => ui.set_update_text(Default::default()),
        2 => { st.cfg.opts.update_skip = info.tag.clone(); st.cfg.save(); ui.set_update_text(Default::default()); }
        _ => {
            ui.set_update_busy(true);
            ui.set_update_text("Downloading the update…".into());
            std::thread::spawn(move || {
                match install(&info) {
                    Ok(()) => post(|_, _| { let _ = slint::quit_event_loop(); }),
                    Err(e) => post(move |ui, st| { ui.set_update_busy(false); ui.set_update_text(Default::default()); crate::toast(ui, st, &format!("Couldn't update: {e}")); }),
                }
            });
        }
    }
}

fn install(info: &Info) -> Result<(), String> {
    let sha_url = info.sha_url.as_ref().ok_or("this release has no checksum file")?;
    let want = String::from_utf8_lossy(&get(sha_url, 4096)?).split_whitespace().next().unwrap_or("").to_lowercase();
    if want.len() != 64 { return Err("bad checksum file".into()); }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let (new, old) = (format!("{}.new", exe.display()), format!("{}.old", exe.display()));
    let bytes = get(&info.exe_url, 80 << 20)?;
    std::fs::write(&new, &bytes).map_err(|e| format!("can't write next to hop.exe ({e})"))?;
    let got = media::file_hash(new.clone()).unwrap_or_default();
    if got != want { let _ = std::fs::remove_file(&new); return Err("the download didn't match its checksum".into()); }
    let _ = std::fs::remove_file(&old);
    if let Err(e) = std::fs::rename(&exe, &old) { let _ = std::fs::remove_file(&new); return Err(format!("can't replace hop.exe ({e})")); }
    if let Err(e) = std::fs::rename(&new, &exe) { let _ = std::fs::rename(&old, &exe); return Err(format!("can't replace hop.exe ({e})")); }
    std::process::Command::new(&exe).arg("--after-update").spawn().map_err(|e| format!("updated, but couldn't restart: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compares_versions() {
        assert!(newer("v0.3.0", "0.2.0"));
        assert!(newer("0.2.1", "0.2.0"));
        assert!(newer("v1.0.0", "0.9.9"));
        assert!(!newer("v0.2.0", "0.2.0"));
        assert!(!newer("v0.1.9", "0.2.0"));
        assert!(!newer("nightly", "0.2.0"));
    }
    #[test]
    fn splits_urls() {
        assert_eq!(split_url("https://api.github.com/repos/a/b").unwrap(), (true, "api.github.com".into(), 443, "/repos/a/b".into()));
        assert_eq!(split_url("http://127.0.0.1:8123/x.json").unwrap(), (false, "127.0.0.1".into(), 8123, "/x.json".into()));
    }
}
