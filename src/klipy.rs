//! [KLIPY](https://klipy.com) GIF search for the launcher, with the user's
//! own (free) API key.
//!
//! KLIPY's terms ask apps to load its media from its own addresses and not to
//! keep copies. So unlike orc.pictures GIFs, these are pasted as links, and
//! results and previews stay in memory only while the launcher is open.
//!
//! The key is part of every request's address: never log one.

use crate::win::wide;
use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_FLAG_SECURE, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

const API: &str = "https://api.klipy.com/api/v1";
/// Search once typing pauses this long: a test key allows 100 requests an
/// hour.
const TYPING_PAUSE: Duration = Duration::from_millis(400);
/// Larger answers are refused.
const MAX_BYTES: usize = 8 * 1024 * 1024;

/// What the launcher says when there are no results to show.
pub type Problem = &'static str;
const BAD_KEY: Problem = "KLIPY did not accept the klipy_key in hyprwin.toml";
const LIMIT: Problem = "This KLIPY key has reached its hourly limit";
const OFFLINE: Problem = "Could not reach KLIPY";
const UNEXPECTED: Problem = "KLIPY sent an unexpected answer";

#[derive(Debug, Clone, PartialEq)]
pub struct Gif {
    pub slug: String,
    pub title: String,
    /// The address of a small picture of it.
    pub preview: String,
    /// The address of the GIF, which is what gets pasted.
    pub link: String,
}

struct State {
    /// The key and search to look up next, and when it was typed.
    wanted: Option<(String, String, Instant)>,
    searching: bool,
    /// The search being looked up right now.
    fetching: Option<String>,
    results: HashMap<String, Result<Vec<Gif>, Problem>>,
    /// Previews by address: `None` while loading, or after failing to.
    previews: HashMap<String, Option<Vec<u8>>>,
    /// Counts the launcher's openings: late answers to an earlier one are
    /// dropped.
    opening: u64,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn state() -> MutexGuard<'static, State> {
    STATE
        .get_or_init(|| {
            Mutex::new(State {
                wanted: None,
                searching: false,
                fetching: None,
                results: HashMap::new(),
                previews: HashMap::new(),
                opening: 0,
            })
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Forgets all results and previews (the launcher closed).
pub fn clear() {
    let mut s = state();
    s.wanted = None;
    s.fetching = None;
    s.results = HashMap::new();
    s.previews = HashMap::new();
    s.opening += 1;
}

/// The GIFs for `query` (what is trending, if empty) in KLIPY's order, or
/// `None` while they load; `done` runs when they are there.
pub fn search(key: &str, query: &str, done: fn()) -> Option<Result<Vec<Gif>, Problem>> {
    let mut s = state();
    if let Some(results) = s.results.get(query) {
        let results = results.clone();
        s.wanted = None;
        return Some(results);
    }
    if s.fetching.as_deref() == Some(query) {
        s.wanted = None;
        return None;
    }
    s.wanted = Some((key.to_string(), query.to_string(), Instant::now()));
    if !s.searching {
        s.searching = std::thread::Builder::new().name("klipy".into()).spawn(move || run_searches(done)).is_ok();
    }
    None
}

/// Runs the wanted searches, each once typing has paused, then ends.
fn run_searches(done: fn()) {
    loop {
        let mut s = state();
        let Some((_, _, typed)) = &s.wanted else {
            s.searching = false;
            return;
        };
        let wait = TYPING_PAUSE.saturating_sub(typed.elapsed());
        if !wait.is_zero() {
            drop(s);
            std::thread::sleep(wait);
            continue;
        }
        let Some((key, query, _)) = s.wanted.take() else { continue };
        let opening = s.opening;
        s.fetching = Some(query.clone());
        drop(s);
        let results = fetch(&key, &query);
        if let Err(problem) = results {
            warn!("klipy: {problem}");
        }
        let mut s = state();
        s.fetching = None;
        if s.opening == opening {
            s.results.insert(query, results);
            drop(s);
            done();
        }
    }
}

fn fetch(key: &str, query: &str) -> Result<Vec<Gif>, Problem> {
    match get(&search_url(key, query).ok_or(BAD_KEY)?).ok_or(OFFLINE)? {
        (200, body) => parse(&body).ok_or(UNEXPECTED),
        (429, _) => Err(LIMIT),
        // An unknown key gets a 404.
        (401 | 403 | 404, _) => Err(BAD_KEY),
        _ => Err(UNEXPECTED),
    }
}

/// `None` if `key` cannot be a key.
fn search_url(key: &str, query: &str) -> Option<String> {
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)) {
        return None;
    }
    let options = "per_page=24&format_filter=gif,jpg&content_filter=medium";
    Some(if query.is_empty() {
        format!("{API}/{key}/gifs/trending?{options}")
    } else {
        format!("{API}/{key}/gifs/search?{options}&q={}", percent_encode(query))
    })
}

fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Reads a search answer. Entries that are not GIFs (keys can have adverts
/// turned on) are left out.
fn parse(json: &[u8]) -> Option<Vec<Gif>> {
    #[derive(Deserialize)]
    struct Answer {
        data: Page,
    }
    #[derive(Deserialize)]
    struct Page {
        data: Vec<serde_json::Value>,
    }
    #[derive(Deserialize)]
    struct Item {
        slug: String,
        #[serde(default)]
        title: String,
        /// Files by size (hd, md, sm, xs), then by format.
        file: HashMap<String, HashMap<String, File>>,
    }
    #[derive(Deserialize)]
    struct File {
        url: String,
    }
    let answer: Answer = serde_json::from_slice(json).ok()?;
    let gif = |value| {
        let item: Item = serde_json::from_value(value).ok()?;
        let find = |format: &str, sizes: [&str; 4]| {
            let urls = sizes.iter().filter_map(|size| Some(&item.file.get(*size)?.get(format)?.url));
            urls.into_iter().find(|url| split_url(url).is_some()).cloned()
        };
        let small = ["sm", "xs", "md", "hd"];
        Some(Gif {
            preview: find("jpg", small).or_else(|| find("gif", small))?,
            link: find("gif", ["hd", "md", "sm", "xs"])?,
            slug: item.slug,
            title: item.title,
        })
    };
    Some(answer.data.data.into_iter().filter_map(gif).collect())
}

/// Takes the preview at `url` (an image file) if it is there. Otherwise
/// loads it, unless that failed before; `done` runs when it arrives.
pub fn take_preview(url: &str, done: fn()) -> Option<Vec<u8>> {
    let mut s = state();
    if let Some(preview) = s.previews.get_mut(url) {
        return preview.take();
    }
    s.previews.insert(url.to_string(), None);
    let (url, opening) = (url.to_string(), s.opening);
    std::thread::spawn(move || {
        if let Some((200, image)) = get(&url) {
            let mut s = state();
            if s.opening == opening {
                s.previews.insert(url, Some(image));
                drop(s);
                done();
            }
        }
    });
    None
}

/// The host and path of an `https` address of KLIPY's.
fn split_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("https://")?;
    let (host, path) = rest.split_at(rest.find('/')?);
    let ours = host == "klipy.com" || host.ends_with(".klipy.com");
    let plain = host.bytes().all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b));
    (ours && plain).then_some((host, path))
}

/// A WinHTTP handle, closed when dropped.
struct Http(*mut c_void);

impl Http {
    fn new(handle: *mut c_void) -> Option<Http> {
        (!handle.is_null()).then_some(Http(handle))
    }
}

impl Drop for Http {
    fn drop(&mut self) {
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// Fetches one of KLIPY's addresses into memory: the status and the body.
fn get(url: &str) -> Option<(u32, Vec<u8>)> {
    let (host, path) = split_url(url)?;
    let agent = wide(concat!("hyprwin/", env!("CARGO_PKG_VERSION")));
    let (host, path, verb) = (wide(host), wide(path), wide("GET"));
    unsafe {
        let session = Http::new(WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0))?;
        WinHttpSetTimeouts(session.0, 10_000, 10_000, 10_000, 10_000);
        let server = Http::new(WinHttpConnect(session.0, host.as_ptr(), 443, 0))?;
        let request = Http::new(WinHttpOpenRequest(
            server.0,
            verb.as_ptr(),
            path.as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        if WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0) == 0
            || WinHttpReceiveResponse(request.0, null_mut()) == 0
        {
            return None;
        }
        let (mut status, mut size) = (0u32, size_of::<u32>() as u32);
        let what = WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER;
        if WinHttpQueryHeaders(request.0, what, null(), (&raw mut status).cast(), &mut size, null_mut()) == 0 {
            return None;
        }
        let mut body = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let mut read = 0;
            if WinHttpReadData(request.0, chunk.as_mut_ptr().cast(), chunk.len() as u32, &mut read) == 0 {
                return None;
            }
            if read == 0 {
                return Some((status, body));
            }
            body.extend_from_slice(&chunk[..read as usize]);
            if body.len() > MAX_BYTES {
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_results_in_order_and_skips_adverts() {
        let json = br#"{"result":true,"data":{"data":[
            {"id":1,"slug":"hello-hi-662","title":"Hello","type":"gif","file":{
                "hd":{"gif":{"url":"https://static.klipy.com/ii/a/hd.gif","width":498,"height":280,"size":9}},
                "sm":{"gif":{"url":"https://static.klipy.com/ii/a/sm.gif"},"jpg":{"url":"https://static.klipy.com/ii/a/sm.jpg"}}}},
            {"type":"ad","content":"<b>buy</b>","width":300,"height":50},
            {"slug":"elsewhere","title":"X","file":{"hd":{"gif":{"url":"https://example.com/x.gif"}}}},
            {"slug":"no-still","title":"Y","file":{"xs":{"gif":{"url":"https://static2.klipy.com/y.gif"}}}}
        ],"current_page":1,"per_page":24,"has_next":true}}"#;
        let gifs = parse(json).unwrap();
        assert_eq!(gifs.len(), 2);
        assert_eq!(gifs[0].title, "Hello");
        assert_eq!(gifs[0].preview, "https://static.klipy.com/ii/a/sm.jpg");
        assert_eq!(gifs[0].link, "https://static.klipy.com/ii/a/hd.gif");
        assert_eq!(gifs[1].preview, gifs[1].link);
        assert!(parse(br#"{"result":false,"errors":{"message":["The provided API key is invalid."]}}"#).is_none());
    }

    #[test]
    fn builds_search_addresses() {
        assert!(search_url("Abc_1-2", "").unwrap().starts_with("https://api.klipy.com/api/v1/Abc_1-2/gifs/trending?"));
        assert!(search_url("k", "caf\u{e9} & cat").unwrap().ends_with("&q=caf%C3%A9%20%26%20cat"));
        assert_eq!(search_url("", "x"), None);
        assert_eq!(search_url("../evil?", "x"), None);
    }

    #[test]
    fn only_uses_klipys_own_addresses() {
        assert_eq!(split_url("https://static.klipy.com/a/b.gif?x=1"), Some(("static.klipy.com", "/a/b.gif?x=1")));
        for url in [
            "http://static.klipy.com/a.gif",
            "https://notklipy.com/a.gif",
            "https://evil.com@static.klipy.com/a.gif",
            "https://static.klipy.com:444/a.gif",
            "https://klipy.com",
        ] {
            assert_eq!(split_url(url), None, "{url}");
        }
    }
}
