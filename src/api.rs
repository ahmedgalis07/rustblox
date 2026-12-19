use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use eframe::egui::{self, Color32};
use serde_json::Value;

use crate::types::{
    Community,
    AvatarAsset, AvatarScales, AvatarState, AvatarTab, BodyColors, FriendProfile, Game, GameExtra,
    GamePassItem, Msg, OmniHome, OutfitItem, PaletteColor, PlayerBadge, Profile,
    ResolvedGameLink, SavedSyncData, ServerItem, Sort, User, UserSearchPage,
};
use crate::video_preview;

pub fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(15))
            .user_agent("rustblox/0.1")
            .build()
    })
}

pub fn get_json(url: &str) -> Result<Value, String> {
    auth_get_json(url, None)
}

pub fn auth_get_json(url: &str, cookie: Option<&str>) -> Result<Value, String> {
    let mut req = agent().get(url);
    if let Some(c) = cookie {
        req = req.set("Cookie", &format!(".ROBLOSECURITY={c}"));
    }
    req.call()
        .map_err(|e| e.to_string())?
        .into_json()
        .map_err(|e| e.to_string())
}

pub fn post_json(url: &str, body: Value) -> Result<Value, String> {
    agent()
        .post(url)
        .send_json(body)
        .map_err(|e| e.to_string())?
        .into_json()
        .map_err(|e| e.to_string())
}

pub fn build_json_req(
    method: &str,
    url: &str,
    cookie: Option<&str>,
    referer: Option<&str>,
    csrf: Option<&str>,
) -> ureq::Request {
    let mut req = agent()
        .request(method, url)
        .set("Content-Type", "application/json")
        .set("Accept", "application/json");
    if let Some(c) = cookie {
        req = req.set("Cookie", &format!(".ROBLOSECURITY={c}"));
    }
    if let Some(r) = referer {
        req = req.set("Referer", r);
    }
    if let Some(t) = csrf {
        req = req.set("x-csrf-token", t);
    }
    req
}

pub fn parse_ureq_err(err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, resp) => {
            if let Ok(v) = resp.into_json::<Value>() {
                if let Some(msg) = v["errors"][0]["message"].as_str() {
                    return msg.to_string();
                }
                if let Some(msg) = v["message"].as_str() {
                    return msg.to_string();
                }
            }
            format!("HTTP {code}")
        }
        e => e.to_string(),
    }
}

/// Last CSRF token Roblox gave us, with the cookie it belongs to. Reusing it saves
/// the extra "403, here is your token" round trip on every POST (including launches).
fn csrf_cache() -> &'static Mutex<Option<(String, String)>> {
    static CACHE: OnceLock<Mutex<Option<(String, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn cached_csrf(cookie: Option<&str>) -> Option<String> {
    let key = cookie.unwrap_or("");
    let guard = csrf_cache().lock().ok()?;
    guard
        .as_ref()
        .filter(|(c, _)| c == key)
        .map(|(_, token)| token.clone())
}

fn store_csrf(cookie: Option<&str>, token: &str) {
    if let Ok(mut guard) = csrf_cache().lock() {
        *guard = Some((cookie.unwrap_or("").to_string(), token.to_string()));
    }
}

pub fn send_csrf(
    method: &str,
    url: &str,
    body: Value,
    cookie: Option<&str>,
    referer: Option<&str>,
) -> Result<ureq::Response, String> {
    let cached = cached_csrf(cookie);
    match build_json_req(method, url, cookie, referer, cached.as_deref()).send_json(body.clone()) {
        Ok(resp) => Ok(resp),
        Err(ureq::Error::Status(403, resp)) => {
            match resp.header("x-csrf-token").map(str::to_string) {
                Some(token) if cached.as_deref() != Some(token.as_str()) => {
                    store_csrf(cookie, &token);
                    build_json_req(method, url, cookie, referer, Some(&token))
                        .send_json(body)
                        .map_err(parse_ureq_err)
                }
                Some(_) => Err(parse_ureq_err(ureq::Error::Status(403, resp))),
                None => Err("403 Forbidden (missing CSRF token)".to_string()),
            }
        }
        Err(e) => Err(parse_ureq_err(e)),
    }
}

/// Gets a CSRF token and opens the connection to Roblox's auth server ahead of
/// time, so pressing Play skips those round trips. Does nothing if a token for
/// this account is already cached.
pub fn prewarm_launch(cookie: &str) {
    if cached_csrf(Some(cookie)).is_some() {
        return;
    }
    let url = "https://auth.roblox.com/v1/authentication-ticket";
    // Without a token Roblox answers 403 and hands one back; no ticket is made.
    if let Err(ureq::Error::Status(403, resp)) =
        build_json_req("POST", url, Some(cookie), Some("https://www.roblox.com/"), None)
            .send_json(serde_json::json!({}))
    {
        if let Some(token) = resp.header("x-csrf-token") {
            store_csrf(Some(cookie), token);
        }
    }
}

pub fn post_csrf(
    url: &str,
    body: Value,
    cookie: Option<&str>,
    referer: Option<&str>,
) -> Result<ureq::Response, String> {
    send_csrf("POST", url, body, cookie, referer)
}

pub fn patch_csrf(
    url: &str,
    body: Value,
    cookie: Option<&str>,
    referer: Option<&str>,
) -> Result<ureq::Response, String> {
    send_csrf("PATCH", url, body, cookie, referer)
}

pub fn extract_roblosecurity(resp: &ureq::Response) -> Option<String> {
    for header in resp.all("set-cookie") {
        if let Some(rest) = header.trim_start().strip_prefix(".ROBLOSECURITY=") {
            let value = rest.split(';').next().unwrap_or("").trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

pub fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn join(ids: &[u64]) -> String {
    ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",")
}

pub fn format_iso_date(iso: &str) -> String {
    let date = iso.split('T').next().unwrap_or("");
    let mut parts = date.split('-');
    if let (Some(y), Some(m), Some(d)) = (parts.next(), parts.next(), parts.next()) {
        if let (Ok(yi), Ok(mi), Ok(di)) = (y.parse::<u32>(), m.parse::<u32>(), d.parse::<u32>()) {
            return format!("{mi}/{di}/{yi}");
        }
    }
    "--".to_string()
}

pub fn format_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

pub fn str_of(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

pub fn game_from_explore(v: &Value) -> Option<Game> {
    if v["isSponsored"].as_bool() == Some(true) {
        return None;
    }
    Some(Game {
        universe_id: v["universeId"].as_u64()?,
        place_id: v["rootPlaceId"].as_u64()?,
        name: v["name"].as_str()?.to_string(),
        creator: str_of(&v["creatorName"]),
        creator_verified: v["creatorHasVerifiedBadge"].as_bool().unwrap_or(false),
        playing: v["playerCount"].as_u64().unwrap_or(0),
        up: v["totalUpVotes"].as_u64().unwrap_or(0),
        down: v["totalDownVotes"].as_u64().unwrap_or(0),
        description: str_of(&v["description"]),
    })
}

static SID_SEQ: AtomicU64 = AtomicU64::new(1);

fn mix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e3779b97f4a7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

pub fn new_session_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SID_SEQ.fetch_add(1, Ordering::Relaxed);
    let a = mix64((nanos as u64) ^ seq.wrapping_mul(0x517cc1b727220a95));
    let b = mix64(((nanos >> 64) as u64) ^ seq ^ 0xa0761d6478bd642f);
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&a.to_le_bytes());
    bytes[8..].copy_from_slice(&b.to_le_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

pub fn val_u64(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
}

pub fn fetch_omni_home(sid: &str, cookie: &str) -> Result<OmniHome, String> {
    let body = serde_json::json!({
        "pageType": "Home",
        "sessionId": sid,
        "supportedTreatmentTypes": ["SortlessGrid", "Carousel"],
    });
    let resp = post_csrf(
        "https://apis.roblox.com/discovery-api/omni-recommendation",
        body,
        Some(cookie),
        Some("https://www.roblox.com/"),
    )?;
    let v: Value = resp.into_json().map_err(|e| e.to_string())?;
    let mut continue_unis = None;
    let mut topics = Vec::new();
    for s in v["sorts"].as_array().into_iter().flatten() {
        let topic = str_of(&s["topic"]);
        let treatment = str_of(&s["treatmentType"]);
        let topic_id = val_u64(&s["topicId"]).unwrap_or(0);
        let lower_topic = topic.to_ascii_lowercase();
        if treatment.eq_ignore_ascii_case("Sponsored") || lower_topic.contains("sponsored") {
            continue;
        }
        let mut row_unis = Vec::new();
        let mut seen = HashSet::new();
        for item in s["recommendationList"].as_array().into_iter().flatten() {
            if item["contentType"].as_str() != Some("Game") {
                continue;
            }
            if item["contentMetadata"]["isSponsored"].as_bool() == Some(true) {
                continue;
            }
            if let Some(uid) = val_u64(&item["contentId"]) {
                if uid > 0 && seen.insert(uid) {
                    row_unis.push(uid);
                    if row_unis.len() >= 24 {
                        break;
                    }
                }
            }
        }
        let is_continue = topic.eq_ignore_ascii_case("Continue") || topic_id == 100000003;
        if is_continue {
            if continue_unis.is_none() {
                continue_unis = Some(row_unis);
            }
        } else if !topic.is_empty() && !row_unis.is_empty() {
            topics.push((topic, row_unis));
        }
    }
    Ok(OmniHome {
        continue_unis,
        topics,
    })
}

pub fn fetch_sorts(sid: &str, cookie: Option<&str>) -> Result<Vec<Sort>, String> {
    let mut out = Vec::new();
    let mut token = String::new();
    let mut explore_err = None;
    for page in 0..3 {
        let mut url = format!(
            "https://apis.roblox.com/explore-api/v1/get-sorts?sessionId={sid}&device=computer&country=all"
        );
        if !token.is_empty() {
            url.push_str(&format!("&sortsPageToken={}", enc(&token)));
        }
        let v = match auth_get_json(&url, cookie) {
            Ok(v) => v,
            Err(e) if page == 0 => {
                explore_err = Some(e);
                break;
            }
            Err(_) => break,
        };
        for s in v["sorts"].as_array().into_iter().flatten() {
            if s["contentType"].as_str() != Some("Games") {
                continue;
            }
            let games: Vec<Game> = s["games"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(game_from_explore)
                .collect();
            let title = str_of(&s["sortDisplayName"]);
            if !games.is_empty()
                && !out
                    .iter()
                    .any(|x: &Sort| x.title.eq_ignore_ascii_case(&title))
            {
                out.push(Sort { title, games });
            }
        }
        token = str_of(&v["nextSortsPageToken"]);
        if token.is_empty() {
            break;
        }
    }

    if let Some(c) = cookie {
        if let Ok(omni) = fetch_omni_home(sid, c) {
            let mut extra_topics = Vec::new();
            let mut needed_ids = Vec::new();
            let mut seen_ids = HashSet::new();
            for (title, unis) in omni.topics {
                if out
                    .iter()
                    .any(|x: &Sort| x.title.eq_ignore_ascii_case(&title))
                    || extra_topics
                        .iter()
                        .any(|(t, _): &(String, Vec<u64>)| t.eq_ignore_ascii_case(&title))
                {
                    continue;
                }
                for &uid in &unis {
                    if seen_ids.insert(uid) {
                        needed_ids.push(uid);
                    }
                }
                extra_topics.push((title, unis));
            }
            if !needed_ids.is_empty() {
                let by_uid: HashMap<u64, Game> = games_by_universe(&needed_ids)
                    .into_iter()
                    .map(|g| (g.universe_id, g))
                    .collect();
                for (title, unis) in extra_topics {
                    let games: Vec<Game> =
                        unis.into_iter().filter_map(|u| by_uid.get(&u).cloned()).collect();
                    if !games.is_empty() {
                        out.push(Sort { title, games });
                    }
                }
            }
        }
    }

    if out.is_empty() {
        if let Some(e) = explore_err {
            return Err(e);
        }
    }
    Ok(out)
}

pub fn search_games(q: &str, sid: &str) -> Result<Vec<Game>, String> {
    let v = get_json(&format!(
        "https://apis.roblox.com/search-api/omni-search?searchQuery={}&sessionId={sid}&pageType=all",
        enc(q)
    ))?;
    let mut out = Vec::new();
    for group in v["searchResults"].as_array().into_iter().flatten() {
        if group["contentGroupType"].as_str() != Some("Game") {
            continue;
        }
        out.extend(
            group["contents"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(game_from_explore),
        );
    }
    Ok(out)
}

pub fn place_universe_cache() -> &'static Mutex<HashMap<u64, u64>> {
    static CACHE: OnceLock<Mutex<HashMap<u64, u64>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn remember_place_universe(place_id: u64, universe_id: u64) {
    if place_id > 0 && universe_id > 0 {
        if let Ok(mut map) = place_universe_cache().lock() {
            map.insert(place_id, universe_id);
        }
    }
}

pub fn cached_universe_of_place(place_id: u64) -> Option<u64> {
    place_universe_cache()
        .lock()
        .ok()
        .and_then(|map| map.get(&place_id).copied())
}

pub fn games_by_universe(ids: &[u64]) -> Vec<Game> {
    let mut unique = Vec::new();
    let mut seen = HashSet::new();
    for &id in ids {
        if id > 0 && seen.insert(id) {
            unique.push(id);
        }
    }
    let mut by_id: HashMap<u64, Game> = HashMap::new();
    for chunk in unique.chunks(50) {
        let list = join(chunk);
        if let Ok(v) = get_json(&format!("https://games.roblox.com/v1/games?universeIds={list}")) {
            for g in v["data"].as_array().into_iter().flatten() {
                let Some(id) = g["id"].as_u64() else { continue };
                let place_id = g["rootPlaceId"].as_u64().unwrap_or(0);
                remember_place_universe(place_id, id);
                by_id.insert(
                    id,
                    Game {
                        universe_id: id,
                        place_id,
                        name: str_of(&g["name"]),
                        creator: str_of(&g["creator"]["name"]),
                        creator_verified: g["creator"]["hasVerifiedBadge"].as_bool().unwrap_or(false),
                        playing: g["playing"].as_u64().unwrap_or(0),
                        up: 0,
                        down: 0,
                        description: str_of(&g["description"]),
                    },
                );
            }
        }
        if let Ok(v) = get_json(&format!(
            "https://games.roblox.com/v1/games/votes?universeIds={list}"
        )) {
            for x in v["data"].as_array().into_iter().flatten() {
                if let Some(game) = x["id"].as_u64().and_then(|id| by_id.get_mut(&id)) {
                    game.up = x["upVotes"].as_u64().unwrap_or(0);
                    game.down = x["downVotes"].as_u64().unwrap_or(0);
                }
            }
        }
    }
    ids.iter().filter_map(|id| by_id.get(id).cloned()).collect()
}

pub fn universe_of_place(place: u64) -> Option<u64> {
    if place == 0 {
        return None;
    }
    if let Some(uid) = cached_universe_of_place(place) {
        return Some(uid);
    }
    let uid = get_json(&format!(
        "https://apis.roblox.com/universes/v1/places/{place}/universe"
    ))
    .ok()?["universeId"]
        .as_u64()?;
    remember_place_universe(place, uid);
    Some(uid)
}

pub fn games_by_places(places: &[u64]) -> Vec<Game> {
    let unis: Vec<u64> = places.iter().filter_map(|p| universe_of_place(*p)).collect();
    games_by_universe(&unis)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedGameLink {
    pub place_id: Option<u64>,
    pub private_server_code: Option<String>,
    pub share_code: Option<String>,
    pub share_type: Option<String>,
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn extract_query_pairs(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .filter_map(|part| {
            let (k, v) = part.split_once('=')?;
            Some((
                url_decode(k).trim().to_ascii_lowercase(),
                url_decode(v).trim().to_string(),
            ))
        })
        .collect()
}

fn trim_link_wrappers(raw: &str) -> &str {
    let mut s = raw.trim();
    loop {
        let next = s
            .strip_prefix('<')
            .and_then(|v| v.strip_suffix('>'))
            .or_else(|| s.strip_prefix('"').and_then(|v| v.strip_suffix('"')))
            .or_else(|| s.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')));
        match next {
            Some(inner) => s = inner.trim(),
            None => return s,
        }
    }
}

fn is_supported_roblox_link(s: &str) -> bool {
    if s.is_empty() || s.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("roblox://") || lower.starts_with("roblox-player:") {
        return true;
    }
    let without_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    let host = without_scheme.split(['/', '?', '#']).next().unwrap_or("");
    host == "roblox.com"
        || host.ends_with(".roblox.com")
        || host == "ro.blox.com"
        || host.ends_with(".ro.blox.com")
}

pub fn parse_game_link(input: &str) -> Option<ParsedGameLink> {
    let cleaned = trim_link_wrappers(input);
    if cleaned.is_empty() {
        return None;
    }
    if let Ok(place_id) = cleaned.parse::<u64>() {
        return (place_id > 0).then(|| ParsedGameLink {
            place_id: Some(place_id),
            ..Default::default()
        });
    }
    if !is_supported_roblox_link(cleaned) {
        return None;
    }

    let lower = cleaned.to_ascii_lowercase();
    if lower.starts_with("roblox-player:") {
        for part in cleaned.split('+') {
            if let Some((k, v)) = part.split_once(':') {
                if k.eq_ignore_ascii_case("placelauncherurl") {
                    let decoded = url_decode(v);
                    if let Some(parsed) = parse_game_link(&decoded) {
                        return Some(parsed);
                    }
                }
            }
        }
        return None;
    }

    let before_frag = cleaned.split('#').next().unwrap_or(cleaned);
    let (path_part, query_opt) = before_frag
        .split_once('?')
        .map_or((before_frag, None), |(p, q)| (p, Some(q)));

    let mut out = ParsedGameLink::default();
    let mut query_sources: Vec<&str> = Vec::new();
    let mut is_share_path = false;

    if let Some(after_scheme) = lower.strip_prefix("roblox://") {
        let orig_after = &path_part[cleaned.len().min("roblox://".len())..];
        if !orig_after.contains('/') && orig_after.contains('=') {
            query_sources.push(orig_after);
        } else if after_scheme == "share" || after_scheme.ends_with("/share") {
            is_share_path = true;
        }
    } else {
        let after_scheme = path_part
            .strip_prefix("https://")
            .or_else(|| path_part.strip_prefix("http://"))
            .or_else(|| path_part.strip_prefix("HTTPS://"))
            .or_else(|| path_part.strip_prefix("HTTP://"))
            .unwrap_or(path_part);
        if let Some((_, rel_path)) = after_scheme.split_once('/') {
            let segs: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
            for (idx, seg) in segs.iter().enumerate() {
                if seg.eq_ignore_ascii_case("games") {
                    if let Some(id) = segs
                        .get(idx + 1)
                        .and_then(|s| s.parse::<u64>().ok())
                        .filter(|&id| id > 0)
                    {
                        out.place_id = Some(id);
                    }
                } else if seg.eq_ignore_ascii_case("share")
                    || seg.eq_ignore_ascii_case("share-links")
                {
                    is_share_path = true;
                }
            }
        }
    }

    if let Some(q) = query_opt {
        query_sources.push(q);
    }

    for q in query_sources {
        for (k, v) in extract_query_pairs(q) {
            if v.is_empty() {
                continue;
            }
            match k.as_str() {
                "placeid" => {
                    if let Ok(id) = v.parse::<u64>() {
                        if id > 0 {
                            out.place_id = Some(id);
                        }
                    }
                }
                "privateserverlinkcode" | "linkcode" => {
                    out.private_server_code = Some(v);
                }
                "code" if is_share_path => {
                    out.share_code = Some(v);
                }
                "type" if is_share_path => {
                    out.share_type = Some(v);
                }
                "af_dp" | "af_web_dp" => {
                    if out.place_id.is_none() {
                        if let Some(nested) = parse_game_link(&v) {
                            out.place_id = nested.place_id;
                            if out.private_server_code.is_none() {
                                out.private_server_code = nested.private_server_code;
                            }
                            if out.share_code.is_none() {
                                out.share_code = nested.share_code;
                                out.share_type = nested.share_type;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if out.place_id.is_some() || out.share_code.is_some() {
        Some(out)
    } else {
        None
    }
}

fn extract_share_link_target(v: &Value) -> Option<(u64, Option<u64>, Option<String>)> {
    for key in [
        "privateServerInviteData",
        "experienceInviteData",
        "experienceDetailsInviteData",
        "notificationExperienceInviteData",
    ] {
        let data = &v[key];
        if data.is_null() {
            continue;
        }
        let place_id = data["placeId"].as_u64().filter(|&id| id > 0).unwrap_or(0);
        let universe_id = data["universeId"].as_u64().filter(|&id| id > 0);
        let link_code = data["linkCode"]
            .as_str()
            .or_else(|| data["privateServerLinkCode"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if place_id > 0 || universe_id.is_some() {
            return Some((place_id, universe_id, link_code));
        }
    }
    None
}

fn resolve_share_link(
    code: &str,
    share_type: Option<&str>,
    cookie: Option<&str>,
) -> Result<(u64, Option<u64>, Option<String>), String> {
    let mut candidate_types: Vec<&str> = Vec::new();
    if let Some(t) = share_type.map(str::trim).filter(|s| !s.is_empty()) {
        candidate_types.push(t);
    }
    for fallback in ["Server", "ExperienceInvite", "ExperienceDetails"] {
        if !candidate_types
            .iter()
            .any(|t| t.eq_ignore_ascii_case(fallback))
        {
            candidate_types.push(fallback);
        }
    }

    for link_type in candidate_types {
        if let Ok(resp) = post_csrf(
            "https://apis.roblox.com/sharelinks/v1/resolve-link",
            serde_json::json!({
                "linkId": code,
                "linkType": link_type,
            }),
            cookie,
            Some("https://www.roblox.com/"),
        ) {
            if let Ok(v) = resp.into_json::<Value>() {
                if let Some(target) = extract_share_link_target(&v) {
                    return Ok(target);
                }
            }
        }
    }

    Err(
        "Could not resolve that Roblox share link. Try pasting the full roblox.com/games/<id>/... URL or Place ID."
            .to_string(),
    )
}

pub fn resolve_game_link(input: &str, cookie: Option<&str>) -> Result<ResolvedGameLink, String> {
    let parsed = parse_game_link(input).ok_or_else(|| {
        "Enter a valid Roblox game URL or numeric Place ID (e.g. https://www.roblox.com/games/1818/...)."
            .to_string()
    })?;

    let mut place_id = parsed.place_id.unwrap_or(0);
    let mut universe_id = None;
    let mut private_server_code = parsed.private_server_code;

    if place_id == 0 {
        if let Some(code) = parsed.share_code.as_deref() {
            let (pid, uid, scode) =
                resolve_share_link(code, parsed.share_type.as_deref(), cookie)?;
            place_id = pid;
            universe_id = uid;
            if private_server_code.is_none() {
                private_server_code = scode;
            }
        }
    }

    let game = if place_id > 0 {
        games_by_places(&[place_id]).into_iter().next().or_else(|| {
            universe_id.and_then(|uid| games_by_universe(&[uid]).into_iter().next())
        })
    } else {
        universe_id.and_then(|uid| games_by_universe(&[uid]).into_iter().next())
    }
    .ok_or_else(|| "No Roblox game found for that URL or Place ID.".to_string())?;

    let target_place_id = if place_id > 0 { place_id } else { game.place_id };
    Ok(ResolvedGameLink {
        game,
        place_id: target_place_id,
        private_server_code,
    })
}

pub fn resolve_game_and_icon_by_place(place_id: u64) -> Option<(Game, Option<String>)> {
    if place_id == 0 {
        return None;
    }
    let game = games_by_places(&[place_id]).into_iter().next()?;
    let icon_url = get_json(&format!(
        "https://thumbnails.roblox.com/v1/games/icons?universeIds={}&returnPolicy=PlaceHolder&size=256x256&format=Png&isCircular=false",
        game.universe_id
    ))
    .ok()
    .and_then(|v| {
        v["data"]
            .as_array()?
            .first()
            .and_then(|item| item["imageUrl"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    Some((game, icon_url))
}

pub fn fetch_user_favorite_games(uid: u64, cookie: &str) -> Result<Vec<u64>, String> {
    let v = auth_get_json(
        &format!("https://games.roblox.com/v2/users/{uid}/favorite/games?sortOrder=Desc&limit=25"),
        Some(cookie),
    )?;
    let mut unis = Vec::new();
    let mut seen = HashSet::new();
    for item in v["data"].as_array().into_iter().flatten() {
        if let Some(id) = item["id"].as_u64() {
            if let Some(pid) = item["rootPlace"]["id"].as_u64() {
                remember_place_universe(pid, id);
            }
            if id > 0 && seen.insert(id) {
                unis.push(id);
            }
        }
    }
    Ok(unis)
}

pub fn fetch_saved_synced(
    cookie: &str,
    uid_opt: Option<u64>,
    local_recent_places: Vec<u64>,
    local_fav_places: Vec<u64>,
) -> SavedSyncData {
    let uid = uid_opt.or_else(|| {
        auth_get_json("https://users.roblox.com/v1/users/authenticated", Some(cookie))
            .ok()
            .and_then(|v| v["id"].as_u64())
    });

    let omni_continue = fetch_omni_home(&new_session_id(), cookie)
        .ok()
        .and_then(|o| o.continue_unis);
    let remote_fav_unis = uid.and_then(|id| fetch_user_favorite_games(id, cookie).ok());

    let local_recent_unis: Vec<u64> = if omni_continue.as_ref().is_some_and(|v| !v.is_empty()) {
        local_recent_places
            .iter()
            .take(8)
            .filter_map(|p| universe_of_place(*p))
            .collect()
    } else {
        local_recent_places
            .iter()
            .filter_map(|p| universe_of_place(*p))
            .collect()
    };

    let local_fav_unis: Vec<u64> = if remote_fav_unis.is_none() {
        local_fav_places
            .iter()
            .filter_map(|p| universe_of_place(*p))
            .collect()
    } else {
        Vec::new()
    };

    let mut all_unis = Vec::new();
    let mut seen = HashSet::new();
    for &u in omni_continue
        .iter()
        .flatten()
        .chain(remote_fav_unis.iter().flatten())
        .chain(local_recent_unis.iter())
        .chain(local_fav_unis.iter())
    {
        if u > 0 && seen.insert(u) {
            all_unis.push(u);
        }
    }

    let by_uid: HashMap<u64, Game> = if all_unis.is_empty() {
        HashMap::new()
    } else {
        games_by_universe(&all_unis)
            .into_iter()
            .map(|g| (g.universe_id, g))
            .collect()
    };

    let resolve_list = |unis: &[u64]| -> Option<Vec<Game>> {
        let resolved: Vec<Game> = unis.iter().filter_map(|u| by_uid.get(u).cloned()).collect();
        if !unis.is_empty() && resolved.is_empty() {
            None
        } else {
            Some(resolved)
        }
    };

    let remote_recent = omni_continue.as_deref().and_then(resolve_list);
    let fallback_recent = if local_recent_unis.is_empty() {
        None
    } else {
        resolve_list(&local_recent_unis)
    };
    let remote_favs = remote_fav_unis.as_deref().and_then(resolve_list);
    let fallback_favs = if remote_fav_unis.is_none() && !local_fav_unis.is_empty() {
        resolve_list(&local_fav_unis)
    } else {
        None
    };

    SavedSyncData {
        remote_recent,
        fallback_recent,
        remote_favs,
        fallback_favs,
    }
}

pub fn fetch_game_extra(universe_id: u64, cookie: Option<&str>) -> GameExtra {
    let mut ex = GameExtra {
        universe_id,
        verified_creator: false,
        favorites: 0,
        visits: 0,
        max_players: 0,
        created: "--".to_string(),
        updated: "--".to_string(),
        genre: "All".to_string(),
        subgenre: String::new(),
        maturity_short: String::new(),
        maturity_detail: String::new(),
        voice_chat: None,
        camera: None,
        is_favorited_api: None,
        can_vote: false,
        user_vote: None,
        media: Vec::new(),
        preview_video_id: None,
        passes: Vec::new(),
        passes_loaded: false,
        servers: Vec::new(),
        servers_cursor: None,
        servers_loaded: false,
    };

    if let Ok(v) = auth_get_json(
        &format!("https://games.roblox.com/v1/games?universeIds={universe_id}"),
        cookie,
    ) {
        let g = &v["data"][0];
        if g.is_object() {
            ex.verified_creator = g["creator"]["hasVerifiedBadge"].as_bool().unwrap_or(false);
            ex.favorites = g["favoritedCount"].as_u64().unwrap_or(0);
            ex.visits = g["visits"].as_u64().unwrap_or(0);
            ex.max_players = g["maxPlayers"].as_u64().unwrap_or(0);
            ex.created = format_iso_date(&str_of(&g["created"]));
            ex.updated = format_iso_date(&str_of(&g["updated"]));
            let gl1 = str_of(&g["genre_l1"]);
            let gl2 = str_of(&g["genre_l2"]);
            let fallback_g = str_of(&g["genre"]);
            ex.genre = if !gl1.is_empty() {
                gl1
            } else if !fallback_g.is_empty() {
                fallback_g
            } else {
                "All".to_string()
            };
            ex.subgenre = gl2;
            ex.is_favorited_api = g["isFavoritedByUser"].as_bool();
        }
    }

    if let Ok(v) = post_json(
        "https://apis.roblox.com/experience-guidelines-api/experience-guidelines/get-age-recommendation",
        serde_json::json!({ "universeId": universe_id }),
    ) {
        let age = &v["ageRecommendationDetails"]["summary"]["ageRecommendation"];
        let short = str_of(&age["displayNameWithHeaderShort"]);
        let name = str_of(&age["displayName"]);
        ex.maturity_short = if !short.is_empty() {
            short
        } else if !name.is_empty() {
            format!("Maturity: {name}")
        } else {
            String::new()
        };
        let descriptors: Vec<String> = v["ageRecommendationDetails"]["descriptorUsages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d["contains"].as_bool() == Some(true))
            .filter_map(|d| {
                let s = str_of(&d["descriptor"]["displayName"]);
                (!s.is_empty()).then_some(s)
            })
            .collect();
        ex.maturity_detail = descriptors.join(", ");
    }

    if let Some(c) = cookie {
        if let Ok(v) = auth_get_json(
            &format!("https://voice.roblox.com/v1/settings/universe/{universe_id}"),
            Some(c),
        ) {
            ex.voice_chat = v["isUniverseEnabledForVoice"].as_bool();
            ex.camera = v["isUniverseEnabledForCamera"].as_bool();
        }
        if let Ok(v) = auth_get_json(
            &format!("https://games.roblox.com/v1/games/{universe_id}/votes/user"),
            Some(c),
        ) {
            ex.can_vote = v["canVote"].as_bool().unwrap_or(false);
            ex.user_vote = v["userVote"].as_bool();
        }
    }

    if let Ok(v) = get_json(&format!(
        "https://games.roblox.com/v2/games/{universe_id}/media"
    )) {
        for m in v["data"].as_array().into_iter().flatten() {
            if m["approved"].as_bool() != Some(false) {
                let is_video = m["assetTypeId"].as_u64() == Some(86)
                    || m["assetType"].as_str() == Some("GamePreviewVideo");
                if is_video && ex.preview_video_id.is_none() {
                    ex.preview_video_id = m["videoId"].as_u64().or_else(|| {
                        m["videoId"].as_str().and_then(|s| s.parse::<u64>().ok())
                    });
                }
            }
        }
        let img_ids: Vec<u64> = v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m["approved"].as_bool() != Some(false))
            .filter_map(|m| m["imageId"].as_u64())
            .take(8)
            .collect();
        if !img_ids.is_empty() {
            if let Ok(t) = get_json(&format!(
                "https://thumbnails.roblox.com/v1/assets?assetIds={}&size=768x432&format=Png&isCircular=false",
                join(&img_ids)
            )) {
                let by_id: HashMap<u64, String> = t["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|d| {
                        let id = d["targetId"].as_u64()?;
                        let url = str_of(&d["imageUrl"]);
                        (!url.is_empty()).then_some((id, url))
                    })
                    .collect();
                for id in img_ids {
                    if let Some(url) = by_id.get(&id) {
                        ex.media.push(url.clone());
                    }
                }
            }
        }
    }

    ex
}

pub fn fetch_game_preview_video_id(universe_id: u64) -> Option<u64> {
    let v = get_json(&format!(
        "https://games.roblox.com/v2/games/{universe_id}/media"
    )).ok()?;
    for m in v["data"].as_array().into_iter().flatten() {
        if m["approved"].as_bool() != Some(false) {
            let is_video = m["assetTypeId"].as_u64() == Some(86)
                || m["assetType"].as_str() == Some("GamePreviewVideo");
            if is_video {
                if let Some(vid) = m["videoId"].as_u64().or_else(|| {
                    m["videoId"].as_str().and_then(|s| s.parse::<u64>().ok())
                }) {
                    if vid > 0 {
                        return Some(vid);
                    }
                }
            }
        }
    }
    None
}

pub fn fetch_and_decode_preview_video(
    video_id: u64,
    max_width: usize,
    cookie: Option<&str>,
) -> Result<video_preview::DecodedPreviewVideo, String> {
    // 1. Try v2/assetId endpoint which provides the signed CDN location URL
    let meta_url = format!("https://assetdelivery.roblox.com/v2/assetId/{video_id}");
    let direct_url = if let Ok(v2_json) = auth_get_json(&meta_url, cookie) {
        v2_json["locations"][0]["location"]
            .as_str()
            .map(str::to_string)
    } else {
        None
    };

    let target_url = direct_url.unwrap_or_else(|| {
        format!("https://assetdelivery.roblox.com/v1/asset/?id={video_id}")
    });

    let resp = agent()
        .get(&target_url)
        .call()
        .map_err(|e| format!("Download video error: {e}"))?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Read video error: {e}"))?;
    video_preview::decode_webm_vp8(&bytes, max_width)
}

pub fn fetch_game_passes(universe_id: u64, cookie: Option<&str>) -> Result<Vec<GamePassItem>, String> {
    let v = auth_get_json(
        &format!(
            "https://apis.roblox.com/game-passes/v1/universes/{universe_id}/game-passes?passView=Full&pageSize=50"
        ),
        cookie,
    )?;
    let mut icon_ids = Vec::new();
    let mut raw: Vec<(GamePassItem, u64)> = v["gamePasses"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|gp| {
            let id = gp["id"].as_u64()?;
            let name = {
                let dn = str_of(&gp["displayName"]);
                if dn.is_empty() {
                    str_of(&gp["name"])
                } else {
                    dn
                }
            };
            let description = str_of(&gp["displayDescription"]);
            let price = gp["price"].as_u64();
            let is_for_sale = gp["isForSale"].as_bool().unwrap_or(false);
            let is_owned = gp["isOwned"].as_bool().unwrap_or(false);
            let icon_id = gp["displayIconImageAssetId"].as_u64().unwrap_or(0);
            if icon_id > 0 {
                icon_ids.push(icon_id);
            }
            Some((
                GamePassItem {
                    id,
                    name,
                    description,
                    price,
                    is_for_sale,
                    is_owned,
                    thumb: String::new(),
                },
                icon_id,
            ))
        })
        .collect();
    let thumbs = fetch_asset_thumbs(&icon_ids);
    let mut passes = Vec::with_capacity(raw.len());
    for (mut item, icon_id) in raw.drain(..) {
        if let Some(url) = thumbs.get(&icon_id) {
            item.thumb = url.clone();
        }
        passes.push(item);
    }
    Ok(passes)
}

pub fn fetch_game_servers(
    place_id: u64,
    cursor: Option<&str>,
    cookie: Option<&str>,
) -> Result<(Vec<ServerItem>, Option<String>), String> {
    let mut url = format!(
        "https://games.roblox.com/v1/games/{place_id}/servers/Public?sortOrder=Desc&limit=25"
    );
    if let Some(c) = cursor.filter(|s| !s.is_empty()) {
        url.push_str("&cursor=");
        url.push_str(&enc(c));
    }
    let v = auth_get_json(&url, cookie)?;
    let next = v["nextPageCursor"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let servers: Vec<ServerItem> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let id = s["id"].as_str()?.to_string();
            Some(ServerItem {
                id,
                playing: s["playing"].as_u64().unwrap_or(0),
                max_players: s["maxPlayers"].as_u64().unwrap_or(0),
                ping: s["ping"].as_u64(),
                fps: s["fps"].as_f64(),
            })
        })
        .collect();
    Ok((servers, next))
}

pub fn vote_game(universe_id: u64, vote: Option<bool>, cookie: &str) -> Result<(), String> {
    patch_csrf(
        &format!("https://games.roblox.com/v1/games/{universe_id}/user-votes"),
        serde_json::json!({ "vote": vote }),
        Some(cookie),
        Some("https://www.roblox.com/"),
    )?;
    Ok(())
}

pub fn favorite_game_api(universe_id: u64, is_fav: bool, cookie: &str) -> Result<(), String> {
    post_csrf(
        &format!("https://games.roblox.com/v1/games/{universe_id}/favorites"),
        serde_json::json!({ "isFavorited": is_fav }),
        Some(cookie),
        Some("https://www.roblox.com/"),
    )?;
    Ok(())
}

/// Card thumbnail size. Cards are at most ~300 px wide, so 480x270 stays sharp at 150 %
/// scaling while being well under half the pixels of 768x432.
const WIDE_THUMB_SIZE: &str = "480x270";
const ICON_THUMB_SIZE: &str = "256x256";

#[derive(Clone, Copy)]
enum ThumbKind {
    Wide,
    Icon,
}

/// One thumbnails API call. Returns finished URLs and the ids Roblox is still rendering.
fn thumb_batch(kind: ThumbKind, ids: &[u64], format: &str) -> Result<(HashMap<u64, String>, Vec<u64>), String> {
    let list = join(ids);
    let url = match kind {
        ThumbKind::Wide => format!(
            "https://thumbnails.roblox.com/v1/games/multiget/thumbnails?universeIds={list}&countPerUniverse=1&defaults=true&size={WIDE_THUMB_SIZE}&format={format}&isCircular=false"
        ),
        ThumbKind::Icon => format!(
            "https://thumbnails.roblox.com/v1/games/icons?universeIds={list}&returnPolicy=PlaceHolder&size={ICON_THUMB_SIZE}&format={format}&isCircular=false"
        ),
    };
    let v = get_json(&url)?;
    let data = v["data"].as_array().ok_or("thumbnail response had no data")?;
    let mut found = HashMap::new();
    let mut pending = Vec::new();
    for d in data {
        let (id, item) = match kind {
            ThumbKind::Wide => (d["universeId"].as_u64(), &d["thumbnails"][0]),
            ThumbKind::Icon => (d["targetId"].as_u64(), d),
        };
        let Some(id) = id else { continue };
        match item["imageUrl"].as_str().filter(|u| !u.is_empty()) {
            Some(u) if item["state"].as_str() != Some("Pending") => {
                found.insert(id, u.to_string());
            }
            _ if item["state"].as_str() == Some("Pending") => pending.push(id),
            _ => {}
        }
    }
    Ok((found, pending))
}

/// WebP is a fraction of the size of PNG for the same picture. Fall back to PNG if the
/// endpoint ever refuses WebP, and give images Roblox is still rendering one retry.
fn thumb_urls(kind: ThumbKind, ids: &[u64]) -> HashMap<u64, String> {
    let fetch = |ids: &[u64]| {
        thumb_batch(kind, ids, "Webp").or_else(|_| thumb_batch(kind, ids, "Png"))
    };
    let Ok((mut found, pending)) = fetch(ids) else {
        return HashMap::new();
    };
    if !pending.is_empty() {
        thread::sleep(Duration::from_millis(1200));
        if let Ok((more, _)) = fetch(&pending) {
            found.extend(more);
        }
    }
    found
}

pub fn fetch_thumbs(ids: Vec<u64>) -> Msg {
    let mut wide = HashMap::new();
    let mut icon = HashMap::new();
    // Every batch (wide + icon, per 50 games) runs at the same time instead of one by one.
    thread::scope(|s| {
        let jobs: Vec<_> = ids
            .chunks(50)
            .flat_map(|chunk| {
                [
                    (ThumbKind::Wide, s.spawn(move || thumb_urls(ThumbKind::Wide, chunk))),
                    (ThumbKind::Icon, s.spawn(move || thumb_urls(ThumbKind::Icon, chunk))),
                ]
            })
            .collect();
        for (kind, job) in jobs {
            let urls = job.join().unwrap_or_default();
            match kind {
                ThumbKind::Wide => wide.extend(urls),
                ThumbKind::Icon => icon.extend(urls),
            }
        }
    });
    Msg::Thumbs { wide, icon }
}

pub fn enrich_users(users: &mut [User], cookie: Option<&str>) {
    if users.is_empty() {
        return;
    }
    for chunk in users.chunks_mut(50) {
        let ids: Vec<u64> = chunk.iter().map(|u| u.id).collect();
        if !ids.is_empty() {
            if let Ok(v) = post_json(
                "https://users.roblox.com/v1/users",
                serde_json::json!({ "userIds": ids, "excludeBannedUsers": false }),
            ) {
                for item in v["data"].as_array().into_iter().flatten() {
                    let Some(uid) = item["id"].as_u64() else { continue };
                    if let Some(u) = chunk.iter_mut().find(|u| u.id == uid) {
                        let name = str_of(&item["name"]);
                        let disp = str_of(&item["displayName"]);
                        if u.name.is_empty() && !name.is_empty() {
                            u.name = name;
                        }
                        if u.display.is_empty() {
                            u.display = if disp.is_empty() { u.name.clone() } else { disp };
                        }
                        u.verified = item["hasVerifiedBadge"].as_bool().unwrap_or(false);
                    }
                }
            }
        }
        if let Ok(h) = get_json(&format!(
            "https://thumbnails.roblox.com/v1/users/avatar-headshot?userIds={}&size=150x150&format=Png&isCircular=false",
            join(&ids)
        )) {
            let map: HashMap<u64, String> = h["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| Some((d["targetId"].as_u64()?, str_of(&d["imageUrl"]))))
                .collect();
            for u in chunk.iter_mut() {
                u.headshot = map.get(&u.id).cloned().unwrap_or_default();
            }
        }
        if let Some(c) = cookie {
            if let Ok(resp) = post_csrf(
                "https://presence.roblox.com/v1/presence/users",
                serde_json::json!({ "userIds": ids }),
                Some(c),
                None,
            ) {
                if let Ok(p) = resp.into_json::<Value>() {
                    for item in p["userPresences"].as_array().into_iter().flatten() {
                        let Some(uid) = item["userId"].as_u64() else { continue };
                        if let Some(u) = chunk.iter_mut().find(|u| u.id == uid) {
                            let kind = item["userPresenceType"].as_u64().unwrap_or(0) as u8;
                            u.presence = if kind == 4 { 0 } else { kind };
                            u.location = str_of(&item["lastLocation"]);
                            u.place_id = item["placeId"].as_u64().or_else(|| item["rootPlaceId"].as_u64());
                        }
                    }
                }
            }
        }
    }
}

pub fn fetch_users_by_ids(ids: &[u64], cookie: Option<&str>) -> Result<Vec<User>, String> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut users = Vec::new();
    for chunk in ids.chunks(100) {
        let v = post_json(
            "https://users.roblox.com/v1/users",
            serde_json::json!({ "userIds": chunk, "excludeBannedUsers": true }),
        )?;
        for u in v["data"].as_array().into_iter().flatten() {
            if let Some(id) = u["id"].as_u64() {
                users.push(User {
                    id,
                    name: str_of(&u["name"]),
                    display: str_of(&u["displayName"]),
                    headshot: String::new(),
                    presence: 0,
                    location: String::new(),
                    place_id: None,
                    verified: u["hasVerifiedBadge"].as_bool().unwrap_or(false),
                });
            }
        }
    }
    enrich_users(&mut users, cookie);
    Ok(users)
}

pub fn search_users_api(
    query: &str,
    cursor: Option<&str>,
    sid: &str,
    cookie: Option<&str>,
) -> Result<UserSearchPage, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(UserSearchPage {
            users: Vec::new(),
            verified: HashSet::new(),
            next_cursor: None,
        });
    }

    let mut users: Vec<User> = Vec::new();
    let mut verified: HashSet<u64> = HashSet::new();
    let mut next_cursor: Option<String> = None;

    let mut omni_url = format!(
        "https://apis.roblox.com/search-api/omni-search?searchQuery={}&sessionId={}&verticalType=user",
        enc(q),
        enc(sid)
    );
    if let Some(tok) = cursor.filter(|s| !s.is_empty()) {
        omni_url.push_str("&pageToken=");
        omni_url.push_str(&enc(tok));
    }

    if let Ok(v) = auth_get_json(&omni_url, cookie) {
        for group in v["searchResults"].as_array().into_iter().flatten() {
            if group["contentGroupType"].as_str() != Some("User") {
                continue;
            }
            for item in group["contents"].as_array().into_iter().flatten() {
                let Some(id) = item["contentId"].as_u64().or_else(|| item["id"].as_u64()) else {
                    continue;
                };
                let name = str_of(&item["username"]);
                let disp = str_of(&item["displayName"]);
                let is_v = item["hasVerifiedBadge"].as_bool() == Some(true);
                if is_v {
                    verified.insert(id);
                }
                if !users.iter().any(|existing| existing.id == id) {
                    users.push(User {
                        id,
                        name: name.clone(),
                        display: if disp.is_empty() { name } else { disp },
                        headshot: String::new(),
                        presence: 0,
                        location: String::new(),
                        place_id: None,
                        verified: is_v,
                    });
                }
            }
        }
        next_cursor = v["nextPageToken"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from);
    }

    if users.is_empty() && cursor.is_none() {
        let v1_url = format!(
            "https://users.roblox.com/v1/users/search?keyword={}&limit=25",
            enc(q)
        );
        let mut req = agent()
            .get(&v1_url)
            .set("Referer", "https://www.roblox.com/");
        if let Some(c) = cookie {
            req = req.set("Cookie", &format!(".ROBLOSECURITY={c}"));
        }
        let v: Value = req
            .call()
            .map_err(|e| e.to_string())?
            .into_json()
            .map_err(|e| e.to_string())?;
        for u in v["data"].as_array().into_iter().flatten() {
            let Some(id) = u["id"].as_u64() else { continue };
            let name = str_of(&u["name"]);
            let disp = str_of(&u["displayName"]);
            let is_v = u["hasVerifiedBadge"].as_bool() == Some(true);
            if is_v {
                verified.insert(id);
            }
            if !users.iter().any(|existing| existing.id == id) {
                users.push(User {
                    id,
                    name: name.clone(),
                    display: if disp.is_empty() { name } else { disp },
                    headshot: String::new(),
                    presence: 0,
                    location: String::new(),
                    place_id: None,
                    verified: is_v,
                });
            }
        }
    }

    enrich_users(&mut users, cookie);
    Ok(UserSearchPage {
        users,
        verified,
        next_cursor,
    })
}

pub fn send_friend_request_api(user_id: u64, cookie: &str) -> Result<(), String> {
    post_csrf(
        &format!("https://friends.roblox.com/v1/users/{user_id}/request-friendship"),
        serde_json::json!({ "friendshipOriginSourceType": 0 }),
        Some(cookie),
        Some("https://www.roblox.com/"),
    )?;
    Ok(())
}

pub fn respond_friend_request_api(
    user_id: u64,
    accept: bool,
    cookie: &str,
) -> Result<(), String> {
    let endpoint = if accept {
        "accept-friend-request"
    } else {
        "decline-friend-request"
    };
    post_csrf(
        &format!("https://friends.roblox.com/v1/users/{user_id}/{endpoint}"),
        serde_json::json!({}),
        Some(cookie),
        Some("https://www.roblox.com/"),
    )?;
    Ok(())
}

fn parse_social_user_page(
    v: &Value,
    cookie: Option<&str>,
) -> Result<(Vec<User>, Option<String>), String> {
    let mut users: Vec<User> = Vec::new();
    let mut seen = HashSet::new();
    let mut missing_ids = Vec::new();

    for u in v["data"].as_array().into_iter().flatten() {
        let Some(id) = u["id"].as_u64() else { continue };
        if !seen.insert(id) {
            continue;
        }
        let name = str_of(&u["name"]);
        let disp = str_of(&u["displayName"]);
        if name.is_empty() {
            missing_ids.push(id);
        }
        users.push(User {
            id,
            name: name.clone(),
            display: if disp.is_empty() { name } else { disp },
            headshot: String::new(),
            presence: 0,
            location: String::new(),
            place_id: None,
            verified: u["hasVerifiedBadge"].as_bool().unwrap_or(false),
        });
    }

    if !missing_ids.is_empty() {
        if let Ok(resolved) = fetch_users_by_ids(&missing_ids, cookie) {
            let map: HashMap<u64, User> = resolved.into_iter().map(|u| (u.id, u)).collect();
            for u in &mut users {
                if let Some(full) = map.get(&u.id) {
                    *u = full.clone();
                }
            }
        }
    }

    enrich_users(&mut users, cookie);
    let next_cursor = v["nextPageCursor"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from);
    Ok((users, next_cursor))
}

pub fn fetch_friend_requests_api(
    cursor: Option<&str>,
    cookie: &str,
) -> Result<(Vec<User>, Option<String>), String> {
    let mut url =
        "https://friends.roblox.com/v1/my/friends/requests?sortOrder=Desc&limit=100".to_string();
    if let Some(c) = cursor.filter(|s| !s.is_empty()) {
        url.push_str("&cursor=");
        url.push_str(&enc(c));
    }
    let v = auth_get_json(&url, Some(cookie))?;
    parse_social_user_page(&v, Some(cookie))
}

pub fn fetch_follow_list_api(
    user_id: u64,
    following: bool,
    cursor: Option<&str>,
    cookie: Option<&str>,
) -> Result<(Vec<User>, Option<String>), String> {
    let kind = if following { "followings" } else { "followers" };
    let mut url = format!(
        "https://friends.roblox.com/v1/users/{user_id}/{kind}?limit=100&sortOrder=Desc"
    );
    if let Some(c) = cursor.filter(|s| !s.is_empty()) {
        url.push_str("&cursor=");
        url.push_str(&enc(c));
    }
    let v = auth_get_json(&url, cookie)?;
    parse_social_user_page(&v, cookie)
}

pub fn build_profile(mut user: User) -> Profile {
    enrich_users(std::slice::from_mut(&mut user), None);
    let friends = get_json(&format!(
        "https://friends.roblox.com/v1/users/{}/friends/count",
        user.id
    ))
    .ok()
    .and_then(|v| v["count"].as_u64())
    .unwrap_or(0);
    let avatar = get_json(&format!(
        "https://thumbnails.roblox.com/v1/users/avatar?userIds={}&size=720x720&format=Png&isCircular=false",
        user.id
    ))
    .ok()
    .map(|v| str_of(&v["data"][0]["imageUrl"]))
    .unwrap_or_default();
    Profile {
        user,
        friends,
        avatar,
        robux: None,
    }
}

pub fn fetch_user_currently_wearing(user_id: u64, cookie: Option<&str>) -> Vec<AvatarAsset> {
    let Ok(v) = get_json(&format!("https://avatar.roblox.com/v1/users/{user_id}/avatar")) else {
        return Vec::new();
    };

    let mut items: Vec<AvatarAsset> = Vec::new();
    let mut seen_ids = HashSet::new();

    if let Some(assets) = v["assets"].as_array() {
        for a in assets {
            let Some(id) = a["id"].as_u64() else { continue };
            if !seen_ids.insert(id) { continue; }
            let mut name = str_of(&a["name"]);
            let type_name = str_of(&a["assetType"]["name"]);
            let type_id = a["assetType"]["id"].as_u64().unwrap_or(0);

            if type_name.ends_with("Animation") {
                if let Some(base) = name.split(" - ").next() {
                    name = base.to_string();
                }
            }

            items.push(AvatarAsset {
                id,
                name,
                asset_type_id: type_id,
                asset_type_name: type_name,
                thumb: String::new(),
                meta: None,
                creator_name: String::new(),
                creator_verified: false,
                price: None,
            });
        }
    }

    if let Some(emotes) = v["emotes"].as_array() {
        for e in emotes {
            let Some(id) = e["assetId"].as_u64() else { continue };
            if !seen_ids.insert(id) { continue; }
            let name = str_of(&e["assetName"]);
            items.push(AvatarAsset {
                id,
                name,
                asset_type_id: 61,
                asset_type_name: "Emote".to_string(),
                thumb: String::new(),
                meta: None,
                creator_name: String::new(),
                creator_verified: false,
                price: None,
            });
        }
    }

    let mut deduped: Vec<AvatarAsset> = Vec::new();
    let mut seen_names = HashSet::new();
    for item in items {
        if item.asset_type_name.ends_with("Animation") {
            if !seen_names.insert(item.name.clone()) {
                continue;
            }
        }
        deduped.push(item);
    }

    let ids: Vec<u64> = deduped.iter().map(|a| a.id).collect();
    let thumbs = fetch_asset_thumbs(&ids);
    for a in &mut deduped {
        a.thumb = thumbs.get(&a.id).cloned().unwrap_or_default();
    }

    enrich_assets(&mut deduped, cookie);

    deduped
}

pub fn update_user_description(cookie: &str, description: &str) -> Result<String, String> {
    let body = serde_json::json!({ "description": description });
    let resp = post_csrf(
        "https://users.roblox.com/v1/users/description",
        body,
        Some(cookie),
        Some("https://www.roblox.com/"),
    )?;
    if resp.status() == 200 {
        Ok(description.to_string())
    } else {
        Err(format!("HTTP error {}", resp.status()))
    }
}

fn fetch_profile_favorites(user_id: u64, cookie: Option<&str>) -> Vec<Game> {
    let url = format!(
        "https://games.roblox.com/v2/users/{user_id}/favorite/games?accessFilter=2&sortOrder=Desc&limit=12"
    );
    let json = if let Some(c) = cookie {
        auth_get_json(&url, Some(c)).or_else(|_| get_json(&url))
    } else {
        get_json(&url)
    };
    let Ok(v) = json else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut fav_ids = Vec::new();
    for item in v["data"].as_array().into_iter().flatten() {
        if let Some(id) = item["id"].as_u64() {
            if let Some(pid) = item["rootPlace"]["id"].as_u64() {
                remember_place_universe(pid, id);
            }
            if id > 0 && seen.insert(id) {
                fav_ids.push(id);
            }
        }
    }
    if fav_ids.is_empty() {
        Vec::new()
    } else {
        games_by_universe(&fav_ids)
    }
}

fn fetch_user_badges(user_id: u64) -> Vec<PlayerBadge> {
    let Ok(v) = get_json(&format!(
        "https://badges.roblox.com/v1/users/{user_id}/badges?limit=12&sortOrder=Desc"
    )) else {
        return Vec::new();
    };
    let mut badges: Vec<PlayerBadge> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| {
            let id = b["id"].as_u64()?;
            Some(PlayerBadge {
                id,
                name: str_of(&b["name"]),
                description: str_of(&b["description"]),
                icon: String::new(),
                awarded_date: str_of(&b["awardedDate"]).chars().take(10).collect(),
            })
        })
        .collect();
    let ids: Vec<u64> = badges.iter().map(|b| b.id).collect();
    if !ids.is_empty() {
        if let Ok(t) = get_json(&format!(
            "https://thumbnails.roblox.com/v1/badges/icons?badgeIds={}&size=150x150&format=Png&isCircular=false",
            join(&ids)
        )) {
            let map: HashMap<u64, String> = t["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| Some((d["targetId"].as_u64()?, str_of(&d["imageUrl"]))))
                .collect();
            for b in &mut badges {
                if let Some(url) = map.get(&b.id) {
                    b.icon = url.clone();
                }
            }
        }
    }
    badges
}

pub fn fetch_friend_profile(mut user: User, cookie: Option<String>) -> Result<FriendProfile, String> {
    let id = user.id;
    let info = get_json(&format!("https://users.roblox.com/v1/users/{id}"))?;
    if let Some(n) = info["name"].as_str() {
        user.name = n.to_string();
    }
    if let Some(d) = info["displayName"].as_str() {
        user.display = d.to_string();
    }
    let description = str_of(&info["description"]);
    let created = str_of(&info["created"]).chars().take(10).collect();
    let verified = info["hasVerifiedBadge"].as_bool().unwrap_or(false);
    user.verified = verified;

    enrich_users(std::slice::from_mut(&mut user), cookie.as_deref());

    if let Ok(hd) = get_json(&format!(
        "https://thumbnails.roblox.com/v1/users/avatar-headshot?userIds={id}&size=420x420&format=Png&isCircular=false"
    )) {
        let hd_url = str_of(&hd["data"][0]["imageUrl"]);
        if !hd_url.is_empty() {
            user.headshot = hd_url;
        }
    }

    let count_of = |endpoint: &str| -> u64 {
        get_json(&format!("https://friends.roblox.com/v1/users/{id}/{endpoint}/count"))
            .ok()
            .and_then(|v| v["count"].as_u64())
            .unwrap_or(0)
    };
    let friends = count_of("friends");
    let followers = count_of("followers");
    let following = count_of("followings");

    let avatar = get_json(&format!(
        "https://thumbnails.roblox.com/v1/users/avatar?userIds={id}&size=720x720&format=Png&isCircular=false"
    ))
    .ok()
    .map(|v| str_of(&v["data"][0]["imageUrl"]))
    .unwrap_or_default();

    let playing_game = user
        .place_id
        .and_then(|pid| games_by_places(&[pid]).into_iter().next());

    let exp_ids: Vec<u64> = get_json(&format!(
        "https://games.roblox.com/v2/users/{id}/games?accessFilter=2&limit=12"
    ))
    .ok()
    .map(|v| {
        v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|g| g["id"].as_u64())
            .collect()
    })
    .unwrap_or_default();
    let experiences = if exp_ids.is_empty() {
        Vec::new()
    } else {
        games_by_universe(&exp_ids)
    };

    let favorites = fetch_profile_favorites(id, cookie.as_deref());
    let badges = fetch_user_badges(id);
    let currently_wearing = fetch_user_currently_wearing(id, cookie.as_deref());

    Ok(FriendProfile {
        user,
        description,
        created,
        verified,
        friends,
        followers,
        following,
        avatar,
        playing_game,
        experiences,
        favorites,
        badges,
        currently_wearing,
    })
}

pub fn fetch_robux_balance(user_id: u64, cookie: &str) -> Option<u64> {
    let urls = [
        format!("https://economy.roblox.com/v1/users/{user_id}/currency"),
        "https://economy.roblox.com/v1/user/currency".to_string(),
    ];
    for url in &urls {
        if let Ok(v) = auth_get_json(url, Some(cookie)) {
            if let Some(robux) = v["robux"].as_u64() {
                return Some(robux);
            }
        }
    }
    None
}

pub fn fetch_user_friends(id: u64, cookie: Option<&str>) -> Result<Vec<User>, String> {
    let v = auth_get_json(
        &format!("https://friends.roblox.com/v1/users/{id}/friends"),
        cookie,
    )?;
    let mut friends: Vec<User> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|u| {
            let name = str_of(&u["name"]);
            let disp = str_of(&u["displayName"]);
            Some(User {
                id: u["id"].as_u64()?,
                name: name.clone(),
                display: if disp.is_empty() { name } else { disp },
                headshot: String::new(),
                presence: 0,
                location: String::new(),
                place_id: None,
                verified: u["hasVerifiedBadge"].as_bool().unwrap_or(false),
            })
        })
        .collect();
    enrich_users(&mut friends, cookie);

    if friends.is_empty() {
        if let Ok(v) = auth_get_json(
            &format!("https://friends.roblox.com/v1/users/{id}/friends/find?limit=50"),
            cookie,
        ) {
            let ids: Vec<u64> = v["PageItems"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x["id"].as_u64())
                .collect();
            if !ids.is_empty() {
                if let Ok(list) = fetch_users_by_ids(&ids, cookie) {
                    friends = list;
                }
            }
        }
    }

    friends.sort_by_key(|f| match f.presence {
        2 => 0,
        1 => 1,
        3 => 2,
        _ => 3,
    });
    Ok(friends)
}

pub fn fetch_authenticated_session(cookie: &str) -> Result<(Profile, Vec<User>), String> {
    let me_json = auth_get_json("https://users.roblox.com/v1/users/authenticated", Some(cookie))?;
    let id = me_json["id"]
        .as_u64()
        .ok_or_else(|| "Session expired or invalid".to_string())?;
    let user = User {
        id,
        name: str_of(&me_json["name"]),
        display: str_of(&me_json["displayName"]),
        headshot: String::new(),
        presence: 1,
        location: String::new(),
        place_id: None,
        verified: me_json["hasVerifiedBadge"].as_bool().unwrap_or(false),
    };
    let mut profile = build_profile(user);
    profile.robux = fetch_robux_balance(id, cookie);

    let friends = fetch_user_friends(id, Some(cookie)).unwrap_or_default();

    Ok((profile, friends))
}

pub fn parse_hex_color(hex: &str) -> Color32 {
    let clean = hex.trim().trim_start_matches('#');
    if clean.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&clean[0..2], 16),
            u8::from_str_radix(&clean[2..4], 16),
            u8::from_str_radix(&clean[4..6], 16),
        ) {
            return Color32::from_rgb(r, g, b);
        }
    }
    Color32::from_rgb(163, 162, 165)
}

pub fn asset_type_id_from_name(name: &str) -> u64 {
    match name {
        "TShirt" | "T-Shirt" => 2,
        "Hat" => 8,
        "Shirt" => 11,
        "Pants" => 12,
        "Head" => 17,
        "Face" => 18,
        "Gear" => 19,
        "Torso" => 27,
        "RightArm" | "Right Arm" => 28,
        "LeftArm" | "Left Arm" => 29,
        "LeftLeg" | "Left Leg" => 30,
        "RightLeg" | "Right Leg" => 31,
        "HairAccessory" | "Hair Accessory" => 41,
        "FaceAccessory" | "Face Accessory" => 42,
        "NeckAccessory" | "Neck Accessory" => 43,
        "ShoulderAccessory" | "Shoulder Accessory" => 44,
        "FrontAccessory" | "Front Accessory" => 45,
        "BackAccessory" | "Back Accessory" => 46,
        "WaistAccessory" | "Waist Accessory" => 47,
        "ClimbAnimation" => 48,
        "DeathAnimation" => 49,
        "FallAnimation" => 50,
        "IdleAnimation" => 51,
        "JumpAnimation" => 52,
        "RunAnimation" => 53,
        "SwimAnimation" => 54,
        "WalkAnimation" => 55,
        "PoseAnimation" => 56,
        "EmoteAnimation" => 61,
        "TShirtAccessory" => 64,
        "ShirtAccessory" => 65,
        "PantsAccessory" => 66,
        "JacketAccessory" => 67,
        "SweaterAccessory" => 68,
        "ShortsAccessory" => 69,
        "LeftShoeAccessory" => 70,
        "RightShoeAccessory" => 71,
        "DressSkirtAccessory" => 72,
        "EyebrowAccessory" => 76,
        "EyelashAccessory" => 77,
        "MoodAnimation" => 78,
        "DynamicHead" => 79,
        "FaceMakeup" => 88,
        "LipMakeup" => 89,
        "EyeMakeup" => 90,
        _ => 0,
    }
}

/// Communities (groups) a user is in, with their role and a square icon.
pub fn fetch_user_communities(user_id: u64, cookie: Option<&str>) -> Result<Vec<Community>, String> {
    let v = auth_get_json(
        &format!("https://groups.roblox.com/v1/users/{user_id}/groups/roles?includeLocked=false"),
        cookie,
    )?;
    let mut list: Vec<Community> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let g = &row["group"];
            Some(Community {
                id: g["id"].as_u64()?,
                name: str_of(&g["name"]),
                members: g["memberCount"].as_u64().unwrap_or(0),
                role: str_of(&row["role"]["name"]),
                verified: g["hasVerifiedBadge"].as_bool().unwrap_or(false),
                icon: String::new(),
            })
        })
        .collect();
    let ids: Vec<u64> = list.iter().map(|c| c.id).collect();
    let mut icons = HashMap::new();
    for chunk in ids.chunks(50) {
        if let Ok(v) = get_json(&format!(
            "https://thumbnails.roblox.com/v1/groups/icons?groupIds={}&size=150x150&format=Png&isCircular=false",
            join(chunk)
        )) {
            for d in v["data"].as_array().into_iter().flatten() {
                if let (Some(id), Some(url)) = (d["targetId"].as_u64(), d["imageUrl"].as_str()) {
                    if !url.is_empty() {
                        icons.insert(id, url.to_string());
                    }
                }
            }
        }
    }
    for c in &mut list {
        c.icon = icons.remove(&c.id).unwrap_or_default();
    }
    list.sort_by(|a, b| b.members.cmp(&a.members));
    Ok(list)
}

pub fn fetch_asset_thumbs(ids: &[u64]) -> HashMap<u64, String> {
    let mut map = HashMap::new();
    for chunk in ids.chunks(50) {
        if chunk.is_empty() {
            continue;
        }
        if let Ok(v) = get_json(&format!(
            "https://thumbnails.roblox.com/v1/assets?assetIds={}&size=150x150&format=Png&isCircular=false",
            join(chunk)
        )) {
            for d in v["data"].as_array().into_iter().flatten() {
                if let (Some(id), Some(url)) = (d["targetId"].as_u64(), d["imageUrl"].as_str()) {
                    if !url.is_empty() {
                        map.insert(id, url.to_string());
                    }
                }
            }
        }
    }
    map
}

pub fn parse_avatar_state_json(v: &Value) -> AvatarState {
    let avatar_type = match v["playerAvatarType"].as_str() {
        Some("R6") => "R6".to_string(),
        _ => "R15".to_string(),
    };
    let s = &v["scales"];
    let scales = AvatarScales {
        height: s["height"].as_f64().unwrap_or(1.0) as f32,
        width: s["width"].as_f64().unwrap_or(1.0) as f32,
        head: s["head"].as_f64().unwrap_or(1.0) as f32,
        depth: s["depth"].as_f64().unwrap_or(1.0) as f32,
        proportion: s["proportion"].as_f64().unwrap_or(0.0) as f32,
        body_type: s["bodyType"].as_f64().unwrap_or(0.0) as f32,
    };
    let c = &v["bodyColors"];
    let colors = BodyColors {
        head: c["headColorId"].as_u64().unwrap_or(194),
        torso: c["torsoColorId"].as_u64().unwrap_or(23),
        right_arm: c["rightArmColorId"].as_u64().unwrap_or(194),
        left_arm: c["leftArmColorId"].as_u64().unwrap_or(194),
        right_leg: c["rightLegColorId"].as_u64().unwrap_or(102),
        left_leg: c["leftLegColorId"].as_u64().unwrap_or(102),
    };
    let mut wearing: Vec<AvatarAsset> = v["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            let id = a["id"].as_u64()?;
            let name = str_of(&a["name"]);
            let type_name = str_of(&a["assetType"]["name"]);
            let type_id = a["assetType"]["id"]
                .as_u64()
                .unwrap_or_else(|| asset_type_id_from_name(&type_name));
            let meta = if a["meta"].is_null() {
                None
            } else {
                Some(a["meta"].clone())
            };
            Some(AvatarAsset {
                id,
                name,
                asset_type_id: type_id,
                asset_type_name: type_name,
                thumb: String::new(),
                meta,
                creator_name: String::new(),
                creator_verified: false,
                price: None,
            })
        })
        .collect();
    let ids: Vec<u64> = wearing.iter().map(|a| a.id).collect();
    let thumbs = fetch_asset_thumbs(&ids);
    for a in &mut wearing {
        a.thumb = thumbs.get(&a.id).cloned().unwrap_or_default();
    }
    AvatarState {
        avatar_type,
        scales,
        colors,
        wearing,
    }
}

pub fn enrich_assets(assets: &mut [AvatarAsset], cookie: Option<&str>) {
    if assets.is_empty() {
        return;
    }
    for chunk in assets.chunks_mut(30) {
        let items: Vec<Value> = chunk
            .iter()
            .map(|a| serde_json::json!({ "itemType": 1, "id": a.id }))
            .collect();
        if let Ok(resp) = post_csrf(
            "https://catalog.roblox.com/v1/catalog/items/details",
            serde_json::json!({ "items": items }),
            cookie,
            Some("https://www.roblox.com/"),
        ) {
            if let Ok(v) = resp.into_json::<Value>() {
                for item in v["data"].as_array().into_iter().flatten() {
                    let Some(id) = item["id"].as_u64() else { continue };
                    if let Some(a) = chunk.iter_mut().find(|a| a.id == id) {
                        let cname = str_of(&item["creatorName"]);
                        if !cname.is_empty() {
                            a.creator_name = cname;
                        }
                        a.creator_verified = item["creatorHasVerifiedBadge"]
                            .as_bool()
                            .unwrap_or(false);
                        a.price = item["price"].as_u64().or_else(|| item["lowestPrice"].as_u64());
                        if let Some(n) = item["name"].as_str() {
                            if !n.is_empty() && !a.asset_type_name.ends_with("Animation") {
                                a.name = n.to_string();
                            }
                        }
                    }
                }
            }
        }
    }
}

pub fn fetch_avatar_state(cookie: &str) -> Result<AvatarState, String> {
    let v = auth_get_json("https://avatar.roblox.com/v1/avatar", Some(cookie))?;
    let mut state = parse_avatar_state_json(&v);
    enrich_assets(&mut state.wearing, Some(cookie));
    Ok(state)
}

pub fn fetch_avatar_palette() -> Vec<PaletteColor> {
    let Ok(v) = get_json("https://avatar.roblox.com/v1/avatar-rules") else {
        return Vec::new();
    };
    v["bodyColorsPalette"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            Some(PaletteColor {
                id: c["brickColorId"].as_u64()?,
                name: str_of(&c["name"]),
                color: parse_hex_color(&str_of(&c["hexColor"])),
            })
        })
        .collect()
}

pub fn fetch_avatar_session(cookie: &str) -> Result<(AvatarState, Vec<PaletteColor>), String> {
    let state = fetch_avatar_state(cookie)?;
    let palette = fetch_avatar_palette();
    Ok((state, palette))
}

pub fn fetch_avatar_inventory(
    user_id: u64,
    tab: AvatarTab,
    cookie: &str,
    cursor: Option<&str>,
) -> Result<(Vec<AvatarAsset>, Option<String>), String> {
    let Some(types) = tab.inventory_query() else {
        return Ok((Vec::new(), None));
    };
    let mut url = format!(
        "https://inventory.roblox.com/v2/users/{user_id}/inventory?assetTypes={types}&limit=50&sortOrder=Desc"
    );
    if let Some(c) = cursor.filter(|s| !s.is_empty()) {
        url.push_str("&cursor=");
        url.push_str(&enc(c));
    }
    let v = auth_get_json(&url, Some(cookie))?;
    let next_cursor = v["nextPageCursor"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut items: Vec<AvatarAsset> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|it| {
            let id = it["assetId"].as_u64()?;
            let name = str_of(&it["name"]);
            let type_name = str_of(&it["assetType"]);
            let type_id = asset_type_id_from_name(&type_name);
            Some(AvatarAsset {
                id,
                name,
                asset_type_id: type_id,
                asset_type_name: type_name,
                thumb: String::new(),
                meta: None,
                creator_name: String::new(),
                creator_verified: false,
                price: None,
            })
        })
        .collect();
    let ids: Vec<u64> = items.iter().map(|a| a.id).collect();
    let thumbs = fetch_asset_thumbs(&ids);
    for a in &mut items {
        a.thumb = thumbs.get(&a.id).cloned().unwrap_or_default();
    }
    enrich_assets(&mut items, Some(cookie));
    Ok((items, next_cursor))
}

fn parse_outfit_list(v: &Value) -> Vec<OutfitItem> {
    v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| {
            Some(OutfitItem {
                id: o["id"].as_u64()?,
                name: str_of(&o["name"]),
                thumb: String::new(),
                is_editable: o["isEditable"].as_bool().unwrap_or(false),
            })
        })
        .collect()
}

pub fn fetch_avatar_outfits(
    user_id: u64,
    page: u32,
    cookie: &str,
) -> Result<(Vec<OutfitItem>, bool), String> {
    let mut outfits: Vec<OutfitItem> = Vec::new();
    let has_more;
    if page == 1 {
        let mut seen = HashSet::new();
        if let Ok(editable_v) = auth_get_json(
            &format!(
                "https://avatar.roblox.com/v1/users/{user_id}/outfits?isEditable=true&page=1&itemsPerPage=50"
            ),
            Some(cookie),
        ) {
            for item in parse_outfit_list(&editable_v) {
                if seen.insert(item.id) {
                    outfits.push(item);
                }
            }
        }
        let all_res = auth_get_json(
            &format!(
                "https://avatar.roblox.com/v1/users/{user_id}/outfits?page=1&itemsPerPage=50"
            ),
            Some(cookie),
        );
        match all_res {
            Ok(v) => {
                let all_items = parse_outfit_list(&v);
                has_more = all_items.len() >= 50;
                for item in all_items {
                    if seen.insert(item.id) {
                        outfits.push(item);
                    }
                }
            }
            Err(e) if outfits.is_empty() => return Err(e),
            Err(_) => has_more = false,
        }
    } else {
        let v = auth_get_json(
            &format!(
                "https://avatar.roblox.com/v1/users/{user_id}/outfits?page={page}&itemsPerPage=50"
            ),
            Some(cookie),
        )?;
        outfits = parse_outfit_list(&v);
        has_more = outfits.len() >= 50;
    }
    let ids: Vec<u64> = outfits.iter().map(|o| o.id).collect();
    for chunk in ids.chunks(50) {
        if chunk.is_empty() {
            continue;
        }
        if let Ok(t) = get_json(&format!(
            "https://thumbnails.roblox.com/v1/users/outfits?userOutfitIds={}&size=150x150&format=Png&isCircular=false",
            join(chunk)
        )) {
            let map: HashMap<u64, String> = t["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| Some((d["targetId"].as_u64()?, str_of(&d["imageUrl"]))))
                .collect();
            for o in &mut outfits {
                if let Some(url) = map.get(&o.id) {
                    o.thumb = url.clone();
                }
            }
        }
    }
    Ok((outfits, has_more))
}

pub fn fetch_user_renders(user_id: u64) -> (String, String) {
    let mut avatar_url = String::new();
    let mut headshot_url = String::new();
    for attempt in 0..5 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(450));
        }
        if avatar_url.is_empty() {
            if let Ok(v) = get_json(&format!(
                "https://thumbnails.roblox.com/v1/users/avatar?userIds={user_id}&size=720x720&format=Png&isCircular=false"
            )) {
                let state = v["data"][0]["state"].as_str().unwrap_or("");
                let url = str_of(&v["data"][0]["imageUrl"]);
                if state == "Completed" && !url.is_empty() {
                    avatar_url = url;
                }
            }
        }
        if headshot_url.is_empty() {
            if let Ok(v) = get_json(&format!(
                "https://thumbnails.roblox.com/v1/users/avatar-headshot?userIds={user_id}&size=150x150&format=Png&isCircular=false"
            )) {
                let state = v["data"][0]["state"].as_str().unwrap_or("");
                let url = str_of(&v["data"][0]["imageUrl"]);
                if state == "Completed" && !url.is_empty() {
                    headshot_url = url;
                }
            }
        }
        if !avatar_url.is_empty() && !headshot_url.is_empty() {
            break;
        }
    }
    (avatar_url, headshot_url)
}

pub fn avatar_assets_payload(assets: &[AvatarAsset]) -> Value {
    let arr: Vec<Value> = assets
        .iter()
        .map(|a| {
            let mut obj = serde_json::json!({ "id": a.id });
            if let Some(m) = &a.meta {
                obj["meta"] = m.clone();
            }
            obj
        })
        .collect();
    serde_json::json!({ "assets": arr })
}

pub fn is_single_slot_asset(asset_type_id: u64) -> bool {
    matches!(
        asset_type_id,
        2 | 11 | 12 | 17 | 18 | 19 | 27 | 28 | 29 | 30 | 31 | 48 | 49 | 50 | 51 | 52 | 53 | 54 | 55
            | 56 | 78 | 79
    )
}

pub fn compute_toggled_assets(wearing: &[AvatarAsset], item: &AvatarAsset) -> (Vec<AvatarAsset>, bool) {
    if wearing.iter().any(|w| w.id == item.id) {
        let next = wearing
            .iter()
            .filter(|w| w.id != item.id)
            .cloned()
            .collect();
        return (next, false);
    }
    let single = if item.asset_type_id != 0 {
        is_single_slot_asset(item.asset_type_id)
    } else {
        is_single_slot_asset(asset_type_id_from_name(&item.asset_type_name))
    };
    let mut next: Vec<AvatarAsset> = if single {
        wearing
            .iter()
            .filter(|w| {
                if item.asset_type_id != 0 && w.asset_type_id != 0 {
                    w.asset_type_id != item.asset_type_id
                } else {
                    !w.asset_type_name.eq_ignore_ascii_case(&item.asset_type_name)
                }
            })
            .cloned()
            .collect()
    } else {
        wearing.to_vec()
    };
    next.push(item.clone());
    (next, true)
}

pub fn post_wearing_assets(cookie: &str, assets: &[AvatarAsset]) -> Result<(), String> {
    let resp = post_csrf(
        "https://avatar.roblox.com/v2/avatar/set-wearing-assets",
        avatar_assets_payload(assets),
        Some(cookie),
        Some("https://www.roblox.com/my/avatar"),
    )?;
    if let Ok(v) = resp.into_json::<Value>() {
        if v["success"].as_bool() == Some(false) {
            return Err("Roblox could not equip one or more selected items.".to_string());
        }
    }
    Ok(())
}

pub fn finish_avatar_update(
    user_id: u64,
    cookie: &str,
    note: String,
) -> Result<(AvatarState, String, String, String), String> {
    let state = fetch_avatar_state(cookie)?;
    let (avatar_url, headshot_url) = fetch_user_renders(user_id);
    Ok((state, avatar_url, headshot_url, note))
}

pub fn apply_avatar_assets(
    user_id: u64,
    cookie: &str,
    assets: &[AvatarAsset],
    note: String,
) -> Result<(AvatarState, String, String, String), String> {
    post_wearing_assets(cookie, assets)?;
    finish_avatar_update(user_id, cookie, note)
}

pub fn apply_avatar_type(
    user_id: u64,
    cookie: &str,
    avatar_type: &str,
) -> Result<(AvatarState, String, String, String), String> {
    post_csrf(
        "https://avatar.roblox.com/v1/avatar/set-player-avatar-type",
        serde_json::json!({ "playerAvatarType": avatar_type }),
        Some(cookie),
        Some("https://www.roblox.com/my/avatar"),
    )?;
    finish_avatar_update(user_id, cookie, format!("Switched avatar rig to {avatar_type}."))
}

pub fn apply_body_colors(
    user_id: u64,
    cookie: &str,
    colors: BodyColors,
) -> Result<(AvatarState, String, String, String), String> {
    post_csrf(
        "https://avatar.roblox.com/v1/avatar/set-body-colors",
        serde_json::json!({
            "headColorId": colors.head,
            "torsoColorId": colors.torso,
            "rightArmColorId": colors.right_arm,
            "leftArmColorId": colors.left_arm,
            "rightLegColorId": colors.right_leg,
            "leftLegColorId": colors.left_leg,
        }),
        Some(cookie),
        Some("https://www.roblox.com/my/avatar"),
    )?;
    finish_avatar_update(user_id, cookie, "Updated avatar skin tone.".to_string())
}

pub fn apply_avatar_scales(
    user_id: u64,
    cookie: &str,
    scales: AvatarScales,
) -> Result<(AvatarState, String, String, String), String> {
    post_csrf(
        "https://avatar.roblox.com/v1/avatar/set-scales",
        serde_json::json!({
            "height": (scales.height * 100.0).round() / 100.0,
            "width": (scales.width * 100.0).round() / 100.0,
            "head": (scales.head * 100.0).round() / 100.0,
            "depth": (scales.depth * 100.0).round() / 100.0,
            "proportion": (scales.proportion * 100.0).round() / 100.0,
            "bodyType": (scales.body_type * 100.0).round() / 100.0,
        }),
        Some(cookie),
        Some("https://www.roblox.com/my/avatar"),
    )?;
    finish_avatar_update(user_id, cookie, "Updated avatar body scales.".to_string())
}

pub fn apply_wear_outfit(
    user_id: u64,
    cookie: &str,
    outfit: &OutfitItem,
) -> Result<(AvatarState, String, String, String), String> {
    let details = auth_get_json(
        &format!("https://avatar.roblox.com/v1/outfits/{}/details", outfit.id),
        Some(cookie),
    )?;
    let parsed = parse_avatar_state_json(&details);
    let _ = post_csrf(
        "https://avatar.roblox.com/v1/avatar/set-player-avatar-type",
        serde_json::json!({ "playerAvatarType": parsed.avatar_type }),
        Some(cookie),
        Some("https://www.roblox.com/my/avatar"),
    );
    let _ = post_csrf(
        "https://avatar.roblox.com/v1/avatar/set-body-colors",
        serde_json::json!({
            "headColorId": parsed.colors.head,
            "torsoColorId": parsed.colors.torso,
            "rightArmColorId": parsed.colors.right_arm,
            "leftArmColorId": parsed.colors.left_arm,
            "rightLegColorId": parsed.colors.right_leg,
            "leftLegColorId": parsed.colors.left_leg,
        }),
        Some(cookie),
        Some("https://www.roblox.com/my/avatar"),
    );
    let s = &details["scale"];
    if s.is_object() {
        let _ = post_csrf(
            "https://avatar.roblox.com/v1/avatar/set-scales",
            s.clone(),
            Some(cookie),
            Some("https://www.roblox.com/my/avatar"),
        );
    }
    post_wearing_assets(cookie, &parsed.wearing)?;
    finish_avatar_update(user_id, cookie, format!("Equipped outfit \"{}\".", outfit.name))
}

fn brick_hex_from_palette(id: u64, palette: &[PaletteColor]) -> String {
    let c = palette
        .iter()
        .find(|p| p.id == id)
        .map(|p| p.color)
        .unwrap_or(eframe::egui::Color32::from_rgb(163, 162, 165));
    format!("{:02X}{:02X}{:02X}", c.r(), c.g(), c.b())
}

pub fn create_avatar_outfit(
    cookie: &str,
    name: &str,
    fallback_state: Option<AvatarState>,
    palette: &[PaletteColor],
) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Please enter an outfit name.".to_string());
    }
    let state = match fallback_state {
        Some(s) => s,
        None => fetch_avatar_state(cookie)?,
    };

    let v2 = auth_get_json("https://avatar.roblox.com/v2/avatar/avatar", Some(cookie)).ok();
    let v4_assets = v2
        .as_ref()
        .and_then(|v| v["assets"].as_array().cloned())
        .map(|arr| {
            arr.into_iter()
                .filter_map(|a| {
                    let id = a["id"].as_u64()?;
                    let mut obj = serde_json::json!({ "id": id });
                    if let Some(m) = a.get("meta").filter(|m| !m.is_null()) {
                        obj["meta"] = m.clone();
                    }
                    Some(obj)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|| {
            state
                .wearing
                .iter()
                .map(|a| {
                    let mut obj = serde_json::json!({ "id": a.id });
                    if let Some(m) = &a.meta {
                        obj["meta"] = m.clone();
                    }
                    obj
                })
                .collect()
        });

    let body_color3s = v2
        .as_ref()
        .and_then(|v| v.get("bodyColor3s").filter(|c| c.is_object()).cloned())
        .unwrap_or_else(|| {
            serde_json::json!({
                "headColor3": brick_hex_from_palette(state.colors.head, palette),
                "torsoColor3": brick_hex_from_palette(state.colors.torso, palette),
                "rightArmColor3": brick_hex_from_palette(state.colors.right_arm, palette),
                "leftArmColor3": brick_hex_from_palette(state.colors.left_arm, palette),
                "rightLegColor3": brick_hex_from_palette(state.colors.right_leg, palette),
                "leftLegColor3": brick_hex_from_palette(state.colors.left_leg, palette),
            })
        });

    let scale_json = v2
        .as_ref()
        .and_then(|v| v.get("scales").filter(|s| s.is_object()).cloned())
        .unwrap_or_else(|| {
            serde_json::json!({
                "height": (state.scales.height * 100.0).round() / 100.0,
                "width": (state.scales.width * 100.0).round() / 100.0,
                "head": (state.scales.head * 100.0).round() / 100.0,
                "depth": (state.scales.depth * 100.0).round() / 100.0,
                "proportion": (state.scales.proportion * 100.0).round() / 100.0,
                "bodyType": (state.scales.body_type * 100.0).round() / 100.0,
            })
        });

    let rig = v2
        .as_ref()
        .and_then(|v| v["playerAvatarType"].as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(state.avatar_type.as_str());

    let v4_body = serde_json::json!({
        "name": trimmed,
        "outfitType": "Avatar",
        "assets": v4_assets,
        "bodyColor3s": body_color3s,
        "scale": scale_json,
        "playerAvatarType": rig,
    });

    match post_csrf(
        "https://avatar.roblox.com/v4/outfits/create",
        v4_body,
        Some(cookie),
        Some("https://www.roblox.com/my/avatar"),
    ) {
        Ok(_) => Ok(format!("Saved outfit \"{trimmed}\".")),
        Err(v4_err) => {
            let asset_ids: Vec<u64> = state.wearing.iter().map(|a| a.id).collect();
            let v1_body = serde_json::json!({
                "name": trimmed,
                "assetIds": asset_ids,
                "bodyColors": {
                    "headColorId": state.colors.head,
                    "torsoColorId": state.colors.torso,
                    "rightArmColorId": state.colors.right_arm,
                    "leftArmColorId": state.colors.left_arm,
                    "rightLegColorId": state.colors.right_leg,
                    "leftLegColorId": state.colors.left_leg,
                },
                "scale": scale_json,
                "playerAvatarType": state.avatar_type,
            });
            match post_csrf(
                "https://avatar.roblox.com/v1/outfits/create",
                v1_body,
                Some(cookie),
                Some("https://www.roblox.com/my/avatar"),
            ) {
                Ok(_) => Ok(format!("Saved outfit \"{trimmed}\".")),
                Err(_) => Err(v4_err),
            }
        }
    }
}

pub fn delete_avatar_outfit(cookie: &str, outfit: &OutfitItem) -> Result<String, String> {
    post_csrf(
        &format!("https://avatar.roblox.com/v1/outfits/{}/delete", outfit.id),
        serde_json::json!({}),
        Some(cookie),
        Some("https://www.roblox.com/my/avatar"),
    )?;
    Ok(format!("Deleted outfit \"{}\".", outfit.name))
}

pub fn start_quick_login(tx: Sender<Msg>, ctx: egui::Context) -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    thread::spawn(move || {
        let send = |m: Msg| {
            let _ = tx.send(m);
            ctx.request_repaint();
        };

        let created = match post_json(
            "https://apis.roblox.com/auth-token-service/v1/login/create",
            serde_json::json!({}),
        ) {
            Ok(v) => v,
            Err(e) => {
                send(Msg::QuickLoginDone(Err(format!(
                    "Could not start Quick Login: {e}"
                ))));
                return;
            }
        };

        let Some(code) = created["code"].as_str().map(str::to_string) else {
            send(Msg::QuickLoginDone(Err(
                "Unexpected response from Roblox Quick Login".to_string(),
            )));
            return;
        };
        let Some(private_key) = created["privateKey"].as_str().map(str::to_string) else {
            send(Msg::QuickLoginDone(Err(
                "Missing private key from Roblox Quick Login".to_string(),
            )));
            return;
        };
        let image_path = str_of(&created["imagePath"]);
        let qr_bytes = if !image_path.is_empty() {
            let qr_url = format!("https://apis.roblox.com/auth-token-service{image_path}");
            agent()
                .get(&qr_url)
                .call()
                .ok()
                .and_then(|resp| {
                    let mut buf = Vec::new();
                    resp.into_reader().take(64 * 1024).read_to_end(&mut buf).ok()?;
                    Some(buf)
                })
        } else {
            None
        };

        send(Msg::QuickLoginCreated {
            code: code.clone(),
            qr_bytes,
        });

        while !flag.load(Ordering::Relaxed) {
            for _ in 0..15 {
                if flag.load(Ordering::Relaxed) {
                    return;
                }
                thread::sleep(Duration::from_millis(200));
            }
            if flag.load(Ordering::Relaxed) {
                return;
            }

            let resp = match post_csrf(
                "https://apis.roblox.com/auth-token-service/v1/login/status",
                serde_json::json!({ "code": code, "privateKey": private_key }),
                None,
                None,
            ) {
                Ok(r) => r,
                Err(e) => {
                    if e.contains("400") || e.contains("404") {
                        send(Msg::QuickLoginDone(Err(
                            "Quick Login code expired. Click New code to try again.".to_string(),
                        )));
                        return;
                    }
                    continue;
                }
            };

            let Ok(v) = resp.into_json::<Value>() else {
                continue;
            };
            let status = str_of(&v["status"]);
            let account = v["accountName"].as_str().map(str::to_string);

            if status == "Validated" {
                match post_csrf(
                    "https://auth.roblox.com/v2/login",
                    serde_json::json!({
                        "ctype": "AuthToken",
                        "cvalue": code,
                        "password": private_key
                    }),
                    None,
                    None,
                ) {
                    Ok(login_resp) => {
                        if let Some(cookie) = extract_roblosecurity(&login_resp) {
                            send(Msg::QuickLoginDone(Ok(cookie)));
                        } else {
                            send(Msg::QuickLoginDone(Err(
                                "Login approved, but Roblox did not return a session cookie."
                                    .to_string(),
                            )));
                        }
                    }
                    Err(e) => {
                        send(Msg::QuickLoginDone(Err(format!("Login failed: {e}"))));
                    }
                }
                return;
            } else {
                send(Msg::QuickLoginStatus {
                    code: code.clone(),
                    status,
                    account,
                });
            }
        }
    });
    cancel
}

pub fn parse_client_version_update(
    v: &Value,
    local_version_folder: Option<&str>,
) -> Option<(String, String)> {
    let upload = str_of(&v["clientVersionUpload"]);
    let version = str_of(&v["version"]);
    let local = local_version_folder?.trim();
    if upload.is_empty() || local.is_empty() || local.eq_ignore_ascii_case(&upload) {
        return None;
    }
    Some((
        if version.is_empty() {
            upload.clone()
        } else {
            version
        },
        upload,
    ))
}

pub fn check_roblox_update(local_player: Option<&std::path::Path>) -> Result<Option<(String, String)>, String> {
    let local_folder = local_player
        .and_then(|p| p.parent())
        .and_then(|d| d.file_name())
        .and_then(|s| s.to_str());
    if local_folder.is_none() {
        return Ok(None);
    }
    let v = get_json("https://clientsettings.roblox.com/v2/client-version/WindowsPlayer")?;
    Ok(parse_client_version_update(&v, local_folder))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_roblox_client_update_when_version_differs() {
        let json = serde_json::json!({
            "version": "0.699.0.6990001",
            "clientVersionUpload": "version-new123456"
        });
        assert_eq!(
            parse_client_version_update(&json, Some("version-old999999")),
            Some(("0.699.0.6990001".to_string(), "version-new123456".to_string()))
        );
        assert_eq!(
            parse_client_version_update(&json, Some("version-new123456")),
            None
        );
        assert_eq!(parse_client_version_update(&json, None), None);
    }

    #[test]
    fn parses_roblox_game_links_and_place_ids() {
        assert_eq!(
            parse_game_link("1818"),
            Some(ParsedGameLink {
                place_id: Some(1818),
                ..Default::default()
            })
        );
        assert_eq!(
            parse_game_link("  <https://www.roblox.com/games/2753915549/Blox-Fruits>  "),
            Some(ParsedGameLink {
                place_id: Some(2753915549),
                ..Default::default()
            })
        );
        assert_eq!(
            parse_game_link("www.roblox.com/en/games/4924922222/Brookhaven-RP?privateServerLinkCode=abc_123"),
            Some(ParsedGameLink {
                place_id: Some(4924922222),
                private_server_code: Some("abc_123".to_string()),
                ..Default::default()
            })
        );
        assert_eq!(
            parse_game_link("https://web.roblox.com/games/start?placeId=1818&launchData=foo"),
            Some(ParsedGameLink {
                place_id: Some(1818),
                ..Default::default()
            })
        );
        assert_eq!(
            parse_game_link("roblox://placeId=920587237"),
            Some(ParsedGameLink {
                place_id: Some(920587237),
                ..Default::default()
            })
        );
        assert_eq!(
            parse_game_link("roblox://experiences/start?placeId=1818&linkCode=secret99"),
            Some(ParsedGameLink {
                place_id: Some(1818),
                private_server_code: Some("secret99".to_string()),
                ..Default::default()
            })
        );
        assert_eq!(
            parse_game_link("https://ro.blox.com/Ebh5?af_dp=roblox%3A%2F%2Fexperiences%2Fstart%3FplaceId%3D1818"),
            Some(ParsedGameLink {
                place_id: Some(1818),
                ..Default::default()
            })
        );
        assert_eq!(
            parse_game_link("https://www.roblox.com/share?code=9f8e7d6c5b4a&type=Server"),
            Some(ParsedGameLink {
                place_id: None,
                private_server_code: None,
                share_code: Some("9f8e7d6c5b4a".to_string()),
                share_type: Some("Server".to_string()),
            })
        );

        assert_eq!(parse_game_link(""), None);
        assert_eq!(parse_game_link("0"), None);
        assert_eq!(parse_game_link("blox fruits"), None);
        assert_eq!(parse_game_link("game 1818"), None);
        assert_eq!(parse_game_link("https://example.com/games/1818"), None);
    }

    #[test]
    fn builds_place_launcher_urls_for_public_job_and_private_links() {
        assert_eq!(
            crate::roblox_process::build_place_launcher_url(1818, None, None),
            "https://assetgame.roblox.com/game/PlaceLauncher.ashx?request=RequestGame&browserTrackerId=0&placeId=1818&isPlayTogetherGame=false"
        );
        assert_eq!(
            crate::roblox_process::build_place_launcher_url(1818, Some("job-1"), None),
            "https://assetgame.roblox.com/game/PlaceLauncher.ashx?request=RequestGameJob&browserTrackerId=0&placeId=1818&gameId=job-1&isPlayTogetherGame=false"
        );
        assert_eq!(
            crate::roblox_process::build_place_launcher_url(1818, None, Some("vip+1")),
            "https://assetgame.roblox.com/game/PlaceLauncher.ashx?request=RequestPrivateGame&browserTrackerId=0&placeId=1818&linkCode=vip%2B1&isPlayTogetherGame=false"
        );
    }
}
