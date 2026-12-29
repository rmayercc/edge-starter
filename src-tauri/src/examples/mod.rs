//! Examples you can keep, copy or delete: now playing (Spotify / Apple Music)
//! with a Spotify like button, Apple Reminders, Apple Photos, weather, and
//! this Mac's CPU / memory / network. Each module stands on its own; the
//! Tauri commands the page calls are at the bottom of this file, and the
//! matching UI is `ui/examples.html` + `ui/examples/*.js`.
//!
//! To drop one, delete its module, its commands here and its entries in
//! `lib.rs`'s `generate_handler!`, plus any permission keys it added to
//! Info.plist / Entitlements.plist.

pub mod agents;
pub mod calendar;
pub mod launcher;
pub mod now_playing;
pub mod photos;
pub mod reminders;
pub mod spotify;
pub mod system;
pub mod weather;

use serde_json::{json, Value};

/// Run blocking work (AppleScript, EventKit, HTTP) off the main thread.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(|| pooled(f)).await.map_err(|e| e.to_string())
}

/// Run `f` in its own autorelease pool. The worker threads have none, so what
/// macOS autoreleases there is only freed when the thread exits, and steady
/// polling keeps it from ever exiting. Calendar connections then pile up until
/// EventKit refuses new ones and reports access as "not determined".
fn pooled<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(target_os = "macos")]
    return objc2::rc::autoreleasepool(|_| f());
    #[cfg(not(target_os = "macos"))]
    f()
}

// ── Now playing + Spotify ──────────────────────────────────────────────────

#[tauri::command]
pub async fn now_playing() -> Result<Option<now_playing::NowPlaying>, String> {
    blocking(now_playing::now_playing).await
}

/// `app`: "Spotify" | "Music"; `action`: "playpause" | "next" | "previous".
#[tauri::command]
pub async fn media_control(app: String, action: String) -> Result<(), String> {
    blocking(move || now_playing::control(&app, &action)).await?
}

#[tauri::command]
pub fn spotify_status() -> spotify::Status {
    spotify::status()
}

/// Opens Spotify sign-in in the browser; resolves once you've signed in.
#[tauri::command]
pub async fn spotify_login() -> Result<(), String> {
    blocking(spotify::login).await?
}

#[tauri::command]
pub async fn spotify_liked(id: String) -> Result<bool, String> {
    if spotify::track_id(&format!("spotify:track:{id}")).is_none() {
        return Err("not a Spotify track id".into());
    }
    blocking(move || spotify::is_liked(&id)).await?
}

#[tauri::command]
pub async fn spotify_set_liked(id: String, liked: bool) -> Result<(), String> {
    if spotify::track_id(&format!("spotify:track:{id}")).is_none() {
        return Err("not a Spotify track id".into());
    }
    blocking(move || spotify::set_liked(&id, liked)).await?
}

// ── Reminders ──────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn reminders_list() -> Result<Value, String> {
    blocking(|| json!({ "access": reminders::access(), "reminders": reminders::list() })).await
}

#[tauri::command]
pub async fn reminders_request_access() -> Result<reminders::Access, String> {
    blocking(reminders::request_access).await
}

#[tauri::command]
pub async fn reminder_set_completed(id: String, completed: bool) -> Result<(), String> {
    blocking(move || reminders::set_completed(&id, completed)).await?
}

/// Adds to your default Reminders list.
#[tauri::command]
pub async fn reminder_add(title: String) -> Result<reminders::Reminder, String> {
    let title: String = title.trim().chars().take(300).collect();
    if title.is_empty() {
        return Err("title is required".into());
    }
    blocking(move || reminders::add(&title)).await?
}

// ── Photos ─────────────────────────────────────────────────────────────────

/// A random Favorite (or a recent photo) as a data URL, plus access state.
#[tauri::command]
pub async fn photos_random() -> Result<Value, String> {
    blocking(|| {
        let access = photos::access();
        let cache = dirs::cache_dir().unwrap_or_default().join("edge-starter");
        let photo = if access == photos::Access::Granted { photos::random(&cache)? } else { None };
        Ok::<_, String>(json!({ "access": access, "photo": photo }))
    })
    .await?
}

#[tauri::command]
pub async fn photos_request_access() -> Result<photos::Access, String> {
    blocking(photos::request_access).await
}

/// Mark or unmark a Favorite in Photos. `asset` is the photo's `asset` field.
#[tauri::command]
pub async fn photo_set_favorite(asset: String, favorite: bool) -> Result<(), String> {
    if !photos::valid_asset_id(&asset) {
        return Err("not a Photos id".into());
    }
    blocking(move || photos::set_favorite(&asset, favorite)).await?
}

// ── Weather + system ───────────────────────────────────────────────────────

#[tauri::command]
pub async fn weather() -> Result<weather::Weather, String> {
    blocking(weather::fetch).await?
}

#[tauri::command]
pub fn system_snapshot() -> system::Snapshot {
    system::snapshot()
}

// ── Launcher ───────────────────────────────────────────────────────────────

/// The buttons in launcher.json, with icons.
#[tauri::command]
pub async fn launcher_config() -> Result<launcher::View, String> {
    blocking(launcher::load).await
}

/// Run a button. The page only says which one; what it runs comes from
/// launcher.json.
#[tauri::command]
pub async fn launcher_run(rev: u64, index: usize) -> Result<(), String> {
    blocking(move || launcher::run(rev, index)).await?
}

// ── Calendar ───────────────────────────────────────────────────────────────

/// Today's and tomorrow's events, plus access state.
#[tauri::command]
pub async fn calendar_events() -> Result<Value, String> {
    blocking(|| json!({ "access": calendar::access(), "events": calendar::list() })).await
}

#[tauri::command]
pub async fn calendar_request_access() -> Result<reminders::Access, String> {
    blocking(calendar::request_access).await
}

/// Open an event's meeting link. `id` is the event's `id` field.
#[tauri::command]
pub async fn calendar_join(id: String) -> Result<(), String> {
    blocking(move || calendar::join(&id)).await?
}

// ── Agent sessions ─────────────────────────────────────────────────────────

/// GitHub Copilot, Hermes and Claude Code sessions, grouped by app.
#[tauri::command]
pub async fn agent_sessions() -> Result<Vec<agents::Group>, String> {
    blocking(agents::list).await
}

/// Open a session in its app: "copilot" | "hermes" | "claude", and its id.
#[tauri::command]
pub async fn agent_open(app: String, id: String) -> Result<(), String> {
    blocking(move || agents::open(&app, &id)).await?
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use objc2::rc::{Retained, Weak};
    use objc2_foundation::NSObject;

    #[test]
    fn pooled_frees_autoreleased_objects() {
        let weak = super::pooled(|| {
            let obj = NSObject::new();
            let weak = Weak::from_retained(&obj);
            let _ = Retained::autorelease_ptr(obj);
            assert!(weak.load().is_some());
            weak
        });
        assert!(weak.load().is_none());
    }
}
