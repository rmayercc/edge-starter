//! Agent sessions: what GitHub Copilot, Hermes and Claude Code are doing right
//! now, what is waiting on you, and how full each session's context is.
//!
//! It only reads what those apps already keep on this Mac. Databases are opened
//! read-only, nothing is written, and nothing leaves the machine:
//!
//! - **GitHub Copilot** (the desktop app): `~/.copilot/data.db` for sessions and
//!   context, the end of `~/.copilot/session-state/<id>/events.jsonl` for open
//!   questions and approvals.
//! - **Hermes**: `~/.hermes/state.db` and `~/.hermes/profiles/*/state.db`.
//! - **Claude Code**: the desktop app's session files, `~/.claude/sessions` (what
//!   each live process is doing) and the end of each transcript (context).
//!
//! These are the apps' private formats, so an update can change them. When one
//! can't be read, its group says so and the others carry on.

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const HOUR: i64 = 3_600_000;
/// Finished sessions stay on the list this long after their last activity.
const IDLE_FOR: i64 = 24 * HOUR;
/// Sessions waiting on you stay longer.
const WAITING_FOR: i64 = 72 * HOUR;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum State {
    NeedsYou,
    Working,
    Idle,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub id: String,
    pub title: String,
    /// The project, or the Hermes profile.
    pub place: String,
    pub state: State,
    /// The open question, or the last thing the agent said.
    pub note: String,
    /// Last activity, in ms since 1970.
    pub at: i64,
    pub tokens: Option<i64>,
    pub limit: Option<i64>,
    /// Started by another session, and reports back to it rather than to you.
    pub child: bool,
    /// Opens this session in its app. Kept on this side: see `open`.
    #[serde(skip)]
    pub link: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    pub key: &'static str,
    pub name: &'static str,
    pub error: Option<String>,
    pub sessions: Vec<Session>,
}

/// Every harness, in display order.
pub fn list() -> Vec<Group> {
    let home = dirs::home_dir().unwrap_or_default();
    let now = now_ms();
    let groups = vec![
        group("copilot", "GitHub Copilot", copilot(&home, now), now),
        group("hermes", "Hermes", hermes(&home, now), now),
        group("claude", "Claude Code", claude(&home, now), now),
    ];
    *LINKS.lock().unwrap() = groups.iter().flat_map(|g| g.sessions.iter().filter_map(|s| Some(((g.key.to_string(), s.id.clone()), s.link.clone()?)))).collect();
    groups
}

/// Each listed session's link, by app and session id.
static LINKS: Mutex<BTreeMap<(String, String), String>> = Mutex::new(BTreeMap::new());

fn group(key: &'static str, name: &'static str, found: Result<Vec<Session>, String>, now: i64) -> Group {
    let (mut sessions, error) = match found {
        Ok(s) => (s, None),
        Err(e) => (vec![], Some(e)),
    };
    sessions.retain(|s| match s.state {
        State::Working => true,
        State::NeedsYou => now - s.at <= WAITING_FOR,
        State::Idle => now - s.at <= IDLE_FOR,
    });
    sessions.sort_by_key(|s| (s.state, -s.at));
    Group { key, name, error, sessions }
}

/// Open a session in its app. The page only says which one; the link comes from
/// the last `list`. A session without one (Claude Code in a terminal) just
/// brings the app forward.
pub fn open(key: &str, id: &str) -> Result<(), String> {
    // By bundle id: Hermes' installer is also called "Hermes", so `open -a` can
    // pick that instead.
    let (app, bundle) = match key {
        "copilot" => ("GitHub Copilot", "com.github.githubapp"),
        "hermes" => ("Hermes", "com.nousresearch.hermes"),
        "claude" => ("Claude", "com.anthropic.claudefordesktop"),
        _ => return Err("unknown app".into()),
    };
    let link = LINKS.lock().unwrap().get(&(key.to_string(), id.to_string())).cloned();
    let ok = std::process::Command::new("/usr/bin/open").args(["-b", bundle]).args(link).status().map_err(|e| e.to_string())?.success();
    if ok { Ok(()) } else { Err(format!("Can't open {app}")) }
}

/// `<base><id>`, if the id is plain enough to go in a link as it is.
fn link(base: &str, id: &str) -> Option<String> {
    let plain = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    plain.then(|| format!("{base}{id}"))
}

/// A bot's chat has to be opened in that bot's profile.
fn hermes_link(id: &str, profile: &str) -> Option<String> {
    let base = link("hermes://open/", id)?;
    if profile.is_empty() {
        return Some(base);
    }
    Some(format!("{base}?{}", url::form_urlencoded::Serializer::new(String::new()).append_pair("profile", profile).finish()))
}

// ── GitHub Copilot ─────────────────────────────────────────────────────────

fn copilot(home: &Path, now: i64) -> Result<Vec<Session>, String> {
    let dir = home.join(".copilot");
    let Some(db) = open_db(&dir.join("data.db"))? else { return Ok(vec![]) };
    // `is_running` stays set if the app crashes, so it only counts while it's open.
    let app_open = std::fs::read_to_string(dir.join("run/app-owner.pid")).ok().and_then(|p| p.trim().parse().ok()).is_some_and(alive);
    let mut q = db
        .prepare(
            "SELECT s.id, coalesce(nullif(s.title, ''), nullif(w.name, ''), 'Untitled'), coalesce(p.name, ''), s.is_running,
                    cast((julianday(s.updated_at) - 2440587.5) * 86400000 AS INTEGER) AS at,
                    s.context_current_tokens, s.context_input_token_limit, w.creator_session_id IS NOT NULL
             FROM sessions s
             LEFT JOIN workspaces w ON w.session_id = s.id
             LEFT JOIN projects p ON p.id = w.project_id
             WHERE s.archived_at IS NULL AND w.archived_at IS NULL AND s.provisional = 0 AND (s.is_running = 1 OR at >= ?1)",
        )
        .map_err(unreadable)?;
    let rows = q
        .query_map([now - WAITING_FOR], |r| {
            Ok((
                Session {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    place: r.get(2)?,
                    state: State::Idle,
                    note: String::new(),
                    at: r.get(4)?,
                    tokens: r.get(5)?,
                    limit: r.get(6)?,
                    child: r.get(7)?,
                    link: link("ghapp://sessions/", &r.get::<_, String>(0)?),
                },
                r.get::<_, bool>(3)?,
            ))
        })
        .map_err(unreadable)?;
    let mut out = vec![];
    for row in rows {
        let (mut s, running) = row.map_err(unreadable)?;
        let talk = cached(&dir.join("session-state").join(&s.id).join("events.jsonl"), |p| copilot_talk(&tail(p, 256 << 10))).unwrap_or_default();
        (s.state, s.note) = settle(running && app_open, talk, s.child);
        out.push(s);
    }
    Ok(out)
}

/// The end of a conversation: a question it is stopped on, and its last words.
#[derive(Debug, Default, Clone, PartialEq)]
struct Talk {
    asking: Option<String>,
    said: String,
    tokens: Option<i64>,
    model: String,
}

/// Work out the state. An agent that ends its turn on a question is waiting on
/// you too, unless it reports to another session.
fn settle(running: bool, talk: Talk, child: bool) -> (State, String) {
    if let Some(q) = talk.asking {
        return (State::NeedsYou, brief(&q));
    }
    if running {
        return (State::Working, brief(&talk.said));
    }
    match closing_question(&talk.said) {
        Some(q) if !child => (State::NeedsYou, q),
        _ => (State::Idle, brief(&talk.said)),
    }
}

fn copilot_talk(text: &str) -> Talk {
    let mut said = String::new();
    let mut open: Vec<(String, String)> = vec![]; // (id, question), oldest first
    for e in json_lines(text) {
        let d = &e["data"];
        let subagent = e["agentId"].is_string();
        match e["type"].as_str().unwrap_or("") {
            "tool.execution_start" if matches!(d["toolName"].as_str(), Some("ask_user" | "exit_plan_mode")) => {
                let a = &d["arguments"];
                let q = ["message", "question", "summary"].iter().find_map(|k| a[k].as_str()).unwrap_or("Has a question for you");
                open.push((str_of(&d["toolCallId"]), q.into()));
            }
            "permission.requested" => {
                let p = &d["permissionRequest"];
                let what = p["fullCommandText"].as_str().or(p["kind"].as_str()).unwrap_or("a step");
                open.push((str_of(&d["requestId"]), format!("Approve: {what}")));
            }
            "tool.execution_complete" | "human_response.recorded" | "permission.completed" => {
                open.retain(|(id, _)| Some(id.as_str()) != d["toolCallId"].as_str() && Some(id.as_str()) != d["requestId"].as_str());
            }
            "abort" | "session.shutdown" => open.clear(),
            "user.message" if !subagent => said.clear(),
            "assistant.message" if !subagent => {
                if let Some(t) = d["content"].as_str().filter(|t| !t.trim().is_empty()) {
                    said = t.into();
                }
            }
            _ => {}
        }
    }
    Talk { asking: open.pop().map(|(_, q)| q), said, ..Default::default() }
}

// ── Hermes ─────────────────────────────────────────────────────────────────

fn hermes(home: &Path, now: i64) -> Result<Vec<Session>, String> {
    let root = home.join(".hermes");
    let gateway_up = read_json(&root.join("gateway.pid")).and_then(|v| v["pid"].as_i64()).is_some_and(|p| alive(p as i32));
    let mut out = hermes_home(&root, "", gateway_up, now)?;
    for dir in subdirs(&root.join("profiles")) {
        let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        out.extend(hermes_home(&dir, &name, gateway_up, now)?);
    }
    Ok(out)
}

fn hermes_home(dir: &Path, profile: &str, gateway_up: bool, now: i64) -> Result<Vec<Session>, String> {
    let Some(db) = open_db(&dir.join("state.db"))? else { return Ok(vec![]) };
    // A turn in progress holds a lease on its conversation, which is named after
    // the first session in the chain (compressing one starts a new session). The
    // gateway also marks the prompt it is answering as started.
    let mut q = db
        .prepare(
            "WITH RECURSIVE recent AS (
               SELECT *, cast(coalesce(last_activity_at, started_at) * 1000 AS INTEGER) AS at FROM sessions
               WHERE archived = 0 AND hidden = 0 AND source <> 'subagent' AND coalesce(end_reason, '') NOT LIKE 'compress%'
                 AND coalesce(last_activity_at, started_at) * 1000 >= ?1
             ),
             chain(id, up) AS (
               SELECT id, id FROM recent
               UNION SELECT c.id, s.parent_session_id FROM chain c JOIN sessions s ON s.id = c.up WHERE s.parent_session_id IS NOT NULL
             )
             SELECT r.id, coalesce(nullif(r.title, ''), nullif(r.display_name, ''), 'Untitled'), coalesce(r.cwd, ''), r.source, r.at,
                    json_extract(r.model_config, '$._usage_anchor.prompt_tokens') + coalesce(json_extract(r.model_config, '$._usage_anchor.completion_tokens'), 0),
                    json_extract(r.model_config, '$._context_route.context_length'),
                    EXISTS (SELECT 1 FROM session_turn_leases l JOIN chain c ON c.up = l.conversation_id WHERE c.id = r.id AND l.expires_at * 1000 > ?2)
                    OR (?3 AND EXISTS (SELECT 1 FROM session_admissions a WHERE a.target_session_id = r.id AND a.status = 'started'))
             FROM recent r",
        )
        .map_err(unreadable)?;
    let mut last = db
        .prepare("SELECT role, coalesce(content, '') FROM messages WHERE session_id = ?1 AND active = 1 AND (role = 'user' OR (role = 'assistant' AND content <> '')) ORDER BY id DESC LIMIT 1")
        .map_err(unreadable)?;
    let rows = q
        .query_map((now - WAITING_FOR, now, gateway_up), |r| {
            Ok((
                Session {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    place: if profile.is_empty() { base_name(&r.get::<_, String>(2)?) } else { profile.into() },
                    state: State::Idle,
                    note: String::new(),
                    at: r.get(4)?,
                    tokens: r.get(5)?,
                    limit: r.get(6)?,
                    child: false,
                    link: hermes_link(&r.get::<_, String>(0)?, profile),
                },
                r.get::<_, String>(3)?,
                r.get::<_, bool>(7)?,
            ))
        })
        .map_err(unreadable)?;
    let mut out = vec![];
    for row in rows {
        let (mut s, source, running) = row.map_err(unreadable)?;
        // Scheduled and background runs are only news while they're running.
        if !running && matches!(source.as_str(), "cron" | "kanban" | "oneshot") {
            continue;
        }
        let (role, text) = last.query_row([&s.id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap_or_default();
        let said = if role == "assistant" { text } else { String::new() };
        (s.state, s.note) = settle(running, Talk { said, ..Default::default() }, false);
        out.push(s);
    }
    Ok(out)
}

// ── Claude Code ────────────────────────────────────────────────────────────

fn claude(home: &Path, now: i64) -> Result<Vec<Session>, String> {
    // What each running Claude Code process says it's doing, by session id.
    let mut live: HashMap<String, Value> = files(&home.join(".claude/sessions"))
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .filter_map(|p| read_json(p))
        .filter(|v| v["spare"] != true && v["pid"].as_i64().is_some_and(|p| alive(p as i32)))
        .map(|v| (str_of(&v["sessionId"]), v))
        .collect();
    let projects = subdirs(&home.join(".claude/projects"));
    let mut out = vec![];

    // Sessions in the desktop app.
    let app = home.join("Library/Application Support/Claude/claude-code-sessions");
    for f in subdirs(&app).iter().flat_map(|d| subdirs(d)).flat_map(|d| files(&d)) {
        if !f.file_name().is_some_and(|n| n.to_string_lossy().starts_with("local_")) {
            continue;
        }
        let Some(v) = cached(&f, |p| read_json(p).map(slim).unwrap_or_default()) else { continue };
        let id = str_of(&v["cliSessionId"]);
        let process = live.remove(&id);
        if v["isArchived"] == true || id.is_empty() {
            continue;
        }
        let at = v["lastActivityAt"].as_i64().unwrap_or(0);
        if process.is_none() && now - at > WAITING_FOR {
            continue;
        }
        out.push(claude_session(&projects, id, str_of(&v["title"]), str_of(&v["cwd"]), at, process.as_ref(), &v));
    }
    // Sessions running in a terminal or an editor.
    for (id, p) in live {
        let at = p["statusUpdatedAt"].as_i64().or(p["startedAt"].as_i64()).unwrap_or(0);
        let s = claude_session(&projects, id, str_of(&p["name"]), str_of(&p["cwd"]), at, Some(&p), &Value::Null);
        if s.tokens.is_some() {
            out.push(s);
        }
    }
    Ok(out)
}

/// Keep only what's used from the app's session file (they run to megabytes).
fn slim(v: Value) -> Value {
    let keep = ["sessionId", "cliSessionId", "title", "cwd", "isArchived", "lastActivityAt", "lastAssistantUuid", "postTurnSummary", "answerBox"];
    keep.iter().map(|k| (k.to_string(), v[*k].clone())).collect::<serde_json::Map<_, _>>().into()
}

fn claude_session(projects: &[PathBuf], id: String, title: String, cwd: String, at: i64, process: Option<&Value>, app: &Value) -> Session {
    let transcript = projects.iter().map(|d| d.join(format!("{id}.jsonl"))).find(|p| p.exists());
    let talk = transcript
        .and_then(|p| {
            cached(&p, |p| {
                // One huge tool result can fill the first window.
                let t = claude_talk(&tail(p, 256 << 10));
                if t.tokens.is_some() { t } else { claude_talk(&tail(p, 4 << 20)) }
            })
        })
        .unwrap_or_default();
    let (state, note) = claude_state(process, app, &talk);
    let place = base_name(&cwd);
    Session {
        title: if !title.is_empty() { title } else if place.is_empty() { "Untitled".into() } else { place.clone() },
        limit: talk.tokens.map(|_| claude_limit(&talk.model)),
        tokens: talk.tokens,
        id,
        place,
        state,
        note,
        at,
        child: false,
        // The app's own id for the session, not Claude Code's.
        link: app["sessionId"].as_str().and_then(|id| link("claude://code/continue?session=", id)),
    }
}

fn claude_state(process: Option<&Value>, app: &Value, talk: &Talk) -> (State, String) {
    let status = process.and_then(|p| p["status"].as_str()).unwrap_or("");
    if status == "waiting" {
        let why = process.and_then(|p| p["waitingFor"].as_str()).unwrap_or("Has a question for you");
        return (State::NeedsYou, brief(why));
    }
    if status == "busy" {
        return (State::Working, brief(&talk.said));
    }
    // The app's own summary of the last turn, if it's still about the last turn.
    let last = app["lastAssistantUuid"].as_str();
    let (answer, summary) = (&app["answerBox"], &app["postTurnSummary"]);
    let ask = answer["ask"].as_str().filter(|_| answer["afterUuid"].as_str() == last);
    let summary_is_current = summary["summarizes_uuid"].as_str() == last && last.is_some();
    let action = summary["needs_action"].as_str().filter(|_| summary_is_current);
    if let Some(q) = ask.or(action).filter(|q| !q.is_empty()) {
        return (State::NeedsYou, brief(q));
    }
    match summary["status_detail"].as_str().filter(|_| summary_is_current) {
        Some(d) => (State::Idle, brief(d)),
        None => settle(false, talk.clone(), false),
    }
}

/// Context in use is everything sent with the last request, plus its reply.
fn claude_talk(text: &str) -> Talk {
    let mut t = Talk::default();
    for e in json_lines(text) {
        if e["type"] != "assistant" || e["isSidechain"] == true {
            continue;
        }
        let m = &e["message"];
        let used: i64 = ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens", "output_tokens"].iter().filter_map(|k| m["usage"][k].as_i64()).sum();
        if used > 0 {
            t.tokens = Some(used);
            t.model = str_of(&m["model"]);
        }
        for part in m["content"].as_array().into_iter().flatten() {
            if let Some(s) = part["text"].as_str().filter(|s| !s.trim().is_empty()) {
                t.said = s.into();
            }
        }
    }
    t
}

/// Claude Code doesn't record the window size, so it comes from the model:
/// 1M tokens, except the 4.5 family and anything older.
fn claude_limit(model: &str) -> i64 {
    if model.contains("-4-5") || model.contains("claude-3") { 200_000 } else { 1_000_000 }
}

// ── Text ───────────────────────────────────────────────────────────────────

/// The first line that says something, without Markdown, cut to fit one row.
fn brief(text: &str) -> String {
    text.lines().map(plain).find(|l| l.chars().any(char::is_alphanumeric)).map(|l| clip(&l)).unwrap_or_default()
}

/// The question a message ends on, if it ends on one.
fn closing_question(text: &str) -> Option<String> {
    let line = text.lines().rev().map(plain).find(|l| !l.is_empty())?;
    if !line.ends_with('?') {
        return None;
    }
    // Only the last sentence of the line.
    let start = line[..line.len() - 1].rfind(['.', '!', '?', ':']).filter(|&i| line[i + 1..].starts_with(' ')).map_or(0, |i| i + 1);
    Some(clip(line[start..].trim()))
}

fn plain(line: &str) -> String {
    unlink(line).replace("**", "").replace('`', "").trim().trim_start_matches(['#', '>', '-', '*', ' ']).trim_end_matches(['*', '_']).trim().to_string()
}

/// `[text](url)` becomes `text`.
fn unlink(line: &str) -> String {
    let (mut out, mut rest) = (String::new(), line);
    while let Some(mid) = rest.find("](") {
        let (Some(open), Some(close)) = (rest[..mid].rfind('['), rest[mid..].find(')')) else { break };
        out += &rest[..open];
        out += &rest[open + 1..mid];
        rest = &rest[mid + close + 1..];
    }
    out + rest
}

fn clip(s: &str) -> String {
    if s.chars().count() <= 200 { s.into() } else { s.chars().take(199).chain(['…']).collect() }
}

/// The folder's name, or nothing for the home folder: that isn't a project.
fn base_name(path: &str) -> String {
    if dirs::home_dir().is_some_and(|h| h == Path::new(path)) {
        return String::new();
    }
    Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

// ── Files and databases ────────────────────────────────────────────────────

/// Open read-only. `None` if the app isn't installed.
fn open_db(path: &Path) -> Result<Option<Connection>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(unreadable)?;
    let _ = db.busy_timeout(Duration::from_millis(500));
    Ok(Some(db))
}

fn unreadable(e: rusqlite::Error) -> String {
    format!("Can't read its sessions ({e})")
}

/// Reuse the last answer for a file until the file changes.
fn cached<T: Clone + Send + 'static>(path: &Path, read: impl FnOnce(&Path) -> T) -> Option<T> {
    type Entry = (SystemTime, u64, Box<dyn std::any::Any + Send>);
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Entry>>> = OnceLock::new();
    let meta = std::fs::metadata(path).ok()?;
    let (modified, len) = (meta.modified().ok()?, meta.len());
    let cache = CACHE.get_or_init(Default::default);
    if let Some((m, l, v)) = cache.lock().unwrap().get(path) {
        if (*m, *l) == (modified, len) {
            return v.downcast_ref::<T>().cloned();
        }
    }
    let v = read(path);
    cache.lock().unwrap().insert(path.into(), (modified, len, Box::new(v.clone())));
    Some(v)
}

/// The last `max` bytes of a file, from the start of a line.
fn tail(path: &Path, max: u64) -> String {
    let read = || -> std::io::Result<String> {
        let mut f = std::fs::File::open(path)?;
        let from = f.metadata()?.len().saturating_sub(max);
        f.seek(SeekFrom::Start(from))?;
        let mut buf = vec![];
        f.take(max).read_to_end(&mut buf)?;
        let text = String::from_utf8_lossy(&buf).into_owned();
        Ok(if from == 0 { text } else { text.split_once('\n').map(|(_, rest)| rest.to_string()).unwrap_or_default() })
    };
    read().unwrap_or_default()
}

fn json_lines(text: &str) -> impl Iterator<Item = Value> + '_ {
    text.lines().filter_map(|l| serde_json::from_str(l).ok())
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn str_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn entries(dir: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path())
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    entries(dir).filter(|p| p.is_dir()).collect()
}

fn files(dir: &Path) -> Vec<PathBuf> {
    entries(dir).filter(|p| p.is_file()).collect()
}

/// Is this process running?
fn alive(pid: i32) -> bool {
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lines(v: &[Value]) -> String {
        v.iter().map(|l| format!("{l}\n")).collect()
    }

    #[test]
    fn copilot_open_question_needs_you_until_answered() {
        let ask = json!({"type": "tool.execution_start", "data": {"toolCallId": "t1", "toolName": "ask_user", "arguments": {"message": "Which work item?"}}});
        let reply = json!({"type": "human_response.recorded", "data": {"requestId": "r1", "toolCallId": "t1"}});
        // Still marked as running while it waits.
        assert_eq!(settle(true, copilot_talk(&lines(&[ask.clone()])), false), (State::NeedsYou, "Which work item?".into()));
        assert_eq!(settle(true, copilot_talk(&lines(&[ask, reply])), false).0, State::Working);
    }

    #[test]
    fn copilot_approvals_need_you_until_decided() {
        let want = json!({"type": "permission.requested", "data": {"requestId": "p1", "permissionRequest": {"kind": "shell", "fullCommandText": "git push"}}});
        let done = json!({"type": "permission.completed", "data": {"requestId": "p1"}});
        assert_eq!(copilot_talk(&lines(&[want.clone()])).asking.as_deref(), Some("Approve: git push"));
        assert_eq!(copilot_talk(&lines(&[want, done])).asking, None);
    }

    #[test]
    fn copilot_subagent_messages_are_not_the_sessions_own() {
        let own = json!({"type": "assistant.message", "data": {"content": "All done."}});
        let sub = json!({"type": "assistant.message", "agentId": "a", "data": {"content": "Shall I go on?"}});
        assert_eq!(copilot_talk(&lines(&[own, sub])).said, "All done.");
    }

    #[test]
    fn closing_questions() {
        assert_eq!(closing_question("Done.\n\nTests pass. **Want me to push it?**\n").as_deref(), Some("Want me to push it?"));
        assert_eq!(closing_question("Should I? I did it anyway."), None);
        assert_eq!(closing_question("Push to `v1.2`?").as_deref(), Some("Push to v1.2?"));
        assert_eq!(closing_question(""), None);
        // A child session's question goes to the session that started it.
        let talk = Talk { said: "Ready to merge?".into(), ..Default::default() };
        assert_eq!(settle(false, talk.clone(), true).0, State::Idle);
        assert_eq!(settle(false, talk, false).0, State::NeedsYou);
    }

    #[test]
    fn briefs_skip_markdown() {
        assert_eq!(brief("\n---\n## **Shipped** the `fix`\nmore"), "Shipped the fix");
        assert_eq!(brief("Pushed [PR 70](https://x.test/a%20b) and [PR 71](https://x.test), see [1]"), "Pushed PR 70 and PR 71, see [1]");
        assert_eq!(brief(&"é".repeat(300)).chars().count(), 200);
    }

    #[test]
    fn claude_context_is_the_last_main_request() {
        let turn = |n: i64, side: bool| json!({"type": "assistant", "isSidechain": side, "message": {"model": "claude-opus-5-6", "content": [{"type": "text", "text": "hi"}],
            "usage": {"input_tokens": 1, "cache_creation_input_tokens": 9, "cache_read_input_tokens": n, "output_tokens": 10}}});
        assert_eq!(claude_talk(&lines(&[turn(100, false), turn(200, false), turn(9000, true)])).tokens, Some(220));
        assert_eq!(claude_limit("claude-opus-5-6"), 1_000_000);
        assert_eq!(claude_limit("claude-haiku-4-5-20251001"), 200_000);
    }

    #[test]
    fn claude_states() {
        let talk = Talk::default();
        let app = |uuid: &str| json!({"lastAssistantUuid": "u1", "answerBox": {"afterUuid": uuid, "ask": "Build it?"},
            "postTurnSummary": {"summarizes_uuid": "u1", "needs_action": "", "status_detail": "report drafted"}});
        assert_eq!(claude_state(None, &app("u1"), &talk), (State::NeedsYou, "Build it?".into()));
        // An old question doesn't count.
        assert_eq!(claude_state(None, &app("u0"), &talk), (State::Idle, "report drafted".into()));
        assert_eq!(claude_state(Some(&json!({"status": "busy"})), &app("u1"), &talk).0, State::Working);
        assert_eq!(claude_state(Some(&json!({"status": "waiting", "waitingFor": "approve Bash"})), &app("u0"), &talk), (State::NeedsYou, "approve Bash".into()));
    }

    #[test]
    fn links_open_the_session() {
        assert_eq!(link("ghapp://sessions/", "174b92da-b78b").as_deref(), Some("ghapp://sessions/174b92da-b78b"));
        assert_eq!(link("ghapp://sessions/", "../x?y=1"), None);
        assert_eq!(hermes_link("local-7e", "").as_deref(), Some("hermes://open/local-7e"));
        assert_eq!(hermes_link("local-7e", "pm & co").as_deref(), Some("hermes://open/local-7e?profile=pm+%26+co"));
        let s = |app| claude_session(&[], "cli".into(), "t".into(), "/x".into(), 0, None, &app).link;
        assert_eq!(s(json!({"sessionId": "local_82c1"})).as_deref(), Some("claude://code/continue?session=local_82c1"));
        assert_eq!(s(Value::Null), None);
    }

    #[test]
    fn stale_sessions_drop_off() {
        let s = |state, hours: i64| Session { id: "x".into(), title: "x".into(), place: "".into(), state, note: "".into(), at: -hours * HOUR, tokens: None, limit: None, child: false, link: None };
        let g = group("k", "K", Ok(vec![s(State::Idle, 30), s(State::Idle, 2), s(State::NeedsYou, 30), s(State::NeedsYou, 80), s(State::Working, 90)]), 0);
        assert_eq!(g.sessions.iter().map(|s| s.state).collect::<Vec<_>>(), [State::NeedsYou, State::Working, State::Idle]);
    }

    /// Prints this Mac's real sessions: `cargo test live_sessions -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_sessions() {
        let t = std::time::Instant::now();
        let groups = list();
        let first = t.elapsed();
        let t = std::time::Instant::now();
        list();
        eprintln!("first read {first:?}, then {:?}", t.elapsed());
        println!("{}", serde_json::to_string(&groups).unwrap());
        for ((app, _), link) in LINKS.lock().unwrap().iter() {
            println!("{app}: {link}");
        }
    }
}
