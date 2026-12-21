//! Tauri command handlers for cloud sync.
//!
//! Thin wrappers over [`CloudSyncState`] and the resolution/library-root helpers.
//! The backend/session live in Tauri-managed state (built at startup, gated on a
//! present config file).

use std::sync::Arc;

// Only used by the desktop-only `locate_track`.
#[cfg(feature = "desktop")]
use rusqlite::OptionalExtension;
use serde::Serialize;
use tauri::State;
// `AppHandle` + the opener plugin back the desktop loopback `sign_in` only.
#[cfg(feature = "desktop")]
use tauri::AppHandle;
#[cfg(feature = "desktop")]
use tauri_plugin_opener::OpenerExt;

// Desktop: the loopback `sign_in`'s browser-open error. Mobile: `complete_sign_in`'s timeout.
#[cfg(any(feature = "desktop", feature = "mobile"))]
use crate::error::CrateError;
use crate::error::Result;
use crate::services::cloud_sync::backend::types::DeviceRecord;
use crate::services::cloud_sync::resolution;
use crate::services::cloud_sync::runtime::{CloudSyncState, OverrideNotice, SyncStatus};
// Only used by `locate_track` (desktop-only: relocates a synced track to a local file).
#[cfg(feature = "desktop")]
use crate::services::LibraryService;

// =============================================================================
// Auth + sync commands (Phase 2)
// =============================================================================

/// Sign in with an identity provider (v1: `"google"`). Desktop loopback flow: opens the system
/// browser for the consent screen; Crate never sees the user's password.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn sign_in(
    provider_id: String,
    state: State<'_, Arc<CloudSyncState>>,
    app_handle: AppHandle,
) -> Result<SyncStatus> {
    let app = app_handle.clone();
    let open_url = move |url: &str| -> Result<()> {
        app.opener()
            .open_url(url.to_string(), None::<String>)
            .map_err(|e| CrateError::CloudSyncAuth(format!("failed to open browser: {e}")))
    };
    state.sign_in(&provider_id, open_url).await
}

/// Begin a native mobile sign-in (v1: `"google"`). Returns the consent URL + callback scheme for
/// the frontend's `ASWebAuthenticationSession` / Custom Tabs session; the frontend hands the
/// resulting `code`/`state` back to [`complete_sign_in`].
#[cfg(feature = "mobile")]
#[tauri::command]
pub async fn begin_sign_in(
    provider_id: String,
    state: State<'_, Arc<CloudSyncState>>,
) -> Result<crate::services::cloud_sync::runtime::BeginSignIn> {
    state.begin_sign_in(&provider_id).await
}

/// Complete a native mobile sign-in with the `code`/`state` the frontend extracted from the OAuth
/// callback URL. `oauth_state` is the OAuth CSRF token (named to avoid clashing with the Tauri
/// `state` handle).
///
/// The whole completion is bounded by [`SIGN_IN_TIMEOUT`]: every leg of the chain (token exchange,
/// App Check mint, `signInWithIdp`, onboarding manifest read) is individually bounded, but a stall
/// anywhere — e.g. a hung native attestation call — would otherwise leave the frontend's invoke
/// promise pending and the sign-in button spinning forever. The promise must always settle.
#[cfg(feature = "mobile")]
#[tauri::command]
pub async fn complete_sign_in(
    code: String,
    oauth_state: String,
    state: State<'_, Arc<CloudSyncState>>,
) -> Result<SyncStatus> {
    /// Generous upper bound: the slowest legitimate chain (30s token exchange + 10s App Check
    /// mint + 60s `signInWithIdp` on a terrible network) still fits.
    const SIGN_IN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
    match tokio::time::timeout(SIGN_IN_TIMEOUT, state.complete_sign_in(&code, &oauth_state)).await {
        Ok(result) => result,
        Err(_) => Err(CrateError::CloudSyncAuth(format!(
            "sign-in timed out after {SIGN_IN_TIMEOUT:?}"
        ))),
    }
}

/// Native iOS **Sign in with Apple** (App Store Guideline 4.8): present the AuthenticationServices
/// sheet, exchange the Apple identity token into Firebase, and return the updated status. iOS-only
/// (the native flow uses AuthenticationServices via objc2); Android keeps the Google OAuth flow.
///
/// Bounded like [`complete_sign_in`]: the native sheet waits on the user (Face ID / consent) and the
/// Firebase exchange follows, so the whole thing is capped — the frontend's invoke promise must
/// always settle. The generous bound sits just above the native module's own 300s authorization
/// timeout so that inner timeout surfaces first.
#[cfg(target_os = "ios")]
#[tauri::command]
pub async fn sign_in_with_apple(state: State<'_, Arc<CloudSyncState>>) -> Result<SyncStatus> {
    const SIGN_IN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(360);
    match tokio::time::timeout(SIGN_IN_TIMEOUT, state.sign_in_with_apple()).await {
        Ok(result) => result,
        Err(_) => Err(CrateError::CloudSyncAuth(format!(
            "apple sign-in timed out after {SIGN_IN_TIMEOUT:?}"
        ))),
    }
}

/// Sign out and clear the stored refresh token.
#[tauri::command]
pub async fn sign_out(state: State<'_, Arc<CloudSyncState>>) -> Result<()> {
    state.sign_out().await
}

/// Current sync status (phase, account email, device identity, last sync/error).
#[tauri::command]
pub async fn get_sync_status(state: State<'_, Arc<CloudSyncState>>) -> Result<SyncStatus> {
    Ok(state.get_status().await)
}

/// Human-readable sync diagnostics (status header + persistent sync-log tail) for the
/// "Copy sync diagnostics" affordance in both apps.
#[tauri::command]
pub async fn get_sync_diagnostics(state: State<'_, Arc<CloudSyncState>>) -> Result<String> {
    Ok(state.diagnostics().await)
}

/// Trigger an immediate push ("Sync now").
#[tauri::command]
pub async fn sync_now(state: State<'_, Arc<CloudSyncState>>) -> Result<()> {
    state.run_push().await
}

/// Trigger an immediate pull.
#[tauri::command]
pub async fn pull_now(state: State<'_, Arc<CloudSyncState>>) -> Result<()> {
    state.run_pull().await
}

/// One-shot foreground sync for mobile, which — unlike desktop — has no always-on poll loop
/// (the loop in `lib.rs` is desktop-gated so the app doesn't drain the battery ticking every
/// 5s). Called on launch and whenever the app returns to the foreground: pull other devices'
/// changes, then push local edits if the dirty queue is non-empty. A no-op when signed out.
///
/// A brief failure is retried here because mobile has no loop to do it: either a retry
/// succeeds, or the failures persist long enough to be shown.
#[tauri::command]
pub async fn sync_foreground(state: State<'_, Arc<CloudSyncState>>) -> Result<()> {
    const RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(5);
    loop {
        let result = state.run_foreground_pass().await;
        let transient = matches!(&result, Err(e) if e.is_transient());
        if !transient || !state.is_retrying_quietly().await {
            return result;
        }
        tokio::time::sleep(RETRY_DELAY).await;
    }
}

/// Schedule opportunistic background sync (iOS BGTaskScheduler / Android WorkManager). Called by
/// the mobile frontend after sign-in — and on launch when already signed in — so background sync
/// only runs for signed-in users. Idempotent; a no-op when signed out. The OS decides actual
/// cadence (both platforms throttle to ~15 min minimum and treat it as opportunistic).
#[cfg(feature = "mobile")]
#[tauri::command]
pub async fn schedule_background_sync(state: State<'_, Arc<CloudSyncState>>) -> Result<()> {
    if !state.is_signed_in().await {
        return Ok(());
    }
    crate::services::cloud_sync::background::schedule();
    Ok(())
}

/// Cancel any scheduled background sync (called on sign-out). No-op on unsupported targets.
#[cfg(feature = "mobile")]
#[tauri::command]
pub async fn cancel_background_sync() -> Result<()> {
    crate::services::cloud_sync::background::cancel();
    Ok(())
}

/// The recent override notices kept in memory (diagnostics; no audit-log UI in v1).
#[tauri::command]
pub async fn get_recent_overrides(
    state: State<'_, Arc<CloudSyncState>>,
) -> Result<Vec<OverrideNotice>> {
    Ok(state.recent_overrides().await)
}

/// List devices registered against the signed-in account.
#[tauri::command]
pub async fn list_devices(state: State<'_, Arc<CloudSyncState>>) -> Result<Vec<DeviceRecord>> {
    state.list_devices().await
}

/// Rename this device (updates the local name + best-effort heartbeat).
#[tauri::command]
pub async fn rename_device(name: String, state: State<'_, Arc<CloudSyncState>>) -> Result<()> {
    state.rename_device(&name).await;
    Ok(())
}

/// Revoke a device. If `device_id` is the current device, also signs out.
#[tauri::command]
pub async fn revoke_device(device_id: String, state: State<'_, Arc<CloudSyncState>>) -> Result<()> {
    state.revoke_device(&device_id).await
}

/// Delete the user's entire cloud vault (manifest + devices + GC + all blobs) and sign
/// out. Local library data is untouched.
#[tauri::command]
pub async fn delete_cloud_vault(state: State<'_, Arc<CloudSyncState>>) -> Result<()> {
    state.delete_cloud_vault().await
}

/// Permanently delete the user's account: all cloud data + the Firebase Auth user, then
/// every local auth trace. The in-app "Delete account" flow (App Store Guideline 5.1.1(v)
/// / Google Play). Local library data is untouched.
#[tauri::command]
pub async fn delete_account(state: State<'_, Arc<CloudSyncState>>) -> Result<()> {
    state.delete_account().await
}

// =============================================================================
// Library roots (Phase 4)
// =============================================================================

#[derive(Clone, Debug, Serialize)]
pub struct LibraryRootInfo {
    pub id: String,
    pub name: String,
    pub local_path: Option<String>,
}

/// List all library roots with their device-local mapping (if any).
#[tauri::command]
pub async fn list_library_roots(
    state: State<'_, Arc<CloudSyncState>>,
) -> Result<Vec<LibraryRootInfo>> {
    state.with_conn(|conn| {
        let mut stmt = conn.prepare(
            r#"
            SELECT lr.id, lr.name, srm.local_absolute_path
            FROM library_roots lr
            LEFT JOIN sync_root_mappings srm ON lr.id = srm.library_root_id
            ORDER BY lr.name
            "#,
        )?;
        let roots = stmt
            .query_map([], |row| {
                Ok(LibraryRootInfo {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    local_path: row.get(2)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(roots)
    })
}

/// Create a new library root (synced).
#[tauri::command]
pub async fn create_library_root(
    name: String,
    state: State<'_, Arc<CloudSyncState>>,
) -> Result<String> {
    state.with_conn(|conn| resolution::register_root(conn, &name))
}

/// Rename a library root (synced).
#[tauri::command]
pub async fn rename_library_root(
    id: String,
    name: String,
    state: State<'_, Arc<CloudSyncState>>,
) -> Result<()> {
    state.with_conn(|conn| resolution::rename_root(conn, &id, &name))
}

/// Delete a library root (synced).
#[tauri::command]
pub async fn remove_library_root(id: String, state: State<'_, Arc<CloudSyncState>>) -> Result<()> {
    state.with_conn(|conn| resolution::remove_root(conn, &id))
}

/// Set the device-local folder mapping for a library root.
#[tauri::command]
pub async fn set_library_root_mapping(
    root_id: String,
    local_path: String,
    state: State<'_, Arc<CloudSyncState>>,
) -> Result<()> {
    state.with_conn(|conn| resolution::set_root_mapping(conn, &root_id, &local_path))
}

/// Suggest library root paths by finding common prefixes of existing track paths.
#[tauri::command]
pub async fn suggest_library_roots(state: State<'_, Arc<CloudSyncState>>) -> Result<Vec<String>> {
    state.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT file_path FROM tracks WHERE library_root_id IS NULL LIMIT 2000",
        )?;
        let paths: Vec<String> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(find_common_prefixes(&paths))
    })
}

/// Locate a track whose file is unavailable. If the track has a `library_root_id`,
/// sets that root's local mapping (all tracks under it become available). Otherwise
/// falls back to relocating the individual track.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn locate_track(
    track_id: String,
    local_path: String,
    state: State<'_, Arc<CloudSyncState>>,
    library: State<'_, LibraryService>,
) -> Result<()> {
    let root_id: Option<String> = state.with_conn(|conn| {
        let outer: Option<Option<String>> = conn
            .query_row(
                "SELECT library_root_id FROM tracks WHERE id = ?1",
                [&track_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?;
        Ok(outer.flatten())
    })?;

    match root_id {
        Some(rid) => {
            // The user pointed us to a directory; set that as the root mapping.
            state.with_conn(|conn| resolution::set_root_mapping(conn, &rid, &local_path))
        }
        None => {
            // No root association — relocate the individual track file.
            library.relocate_track(&track_id, std::path::Path::new(&local_path), false)?;
            Ok(())
        }
    }
}

// =============================================================================
// Helpers
// =============================================================================

/// Derive common directory prefixes from a list of absolute file paths.
fn find_common_prefixes(paths: &[String]) -> Vec<String> {
    use std::collections::HashMap;
    use std::path::Path;

    let mut dir_counts: HashMap<String, usize> = HashMap::new();
    for p in paths {
        if let Some(parent) = Path::new(p).parent() {
            let dir = parent.to_string_lossy().to_string();
            *dir_counts.entry(dir).or_insert(0) += 1;
        }
    }

    // Keep directories that contain at least 3 tracks, then collapse to the
    // shortest prefix that still captures the majority.
    let mut prefixes: Vec<(String, usize)> = dir_counts
        .into_iter()
        .filter(|(_, count)| *count >= 3)
        .collect();
    prefixes.sort_by_key(|b| std::cmp::Reverse(b.1));

    // Deduplicate: if a parent of an entry is already in the list, skip the child.
    let mut result: Vec<String> = Vec::new();
    for (dir, _) in &prefixes {
        let dominated = result
            .iter()
            .any(|existing| dir.starts_with(existing.as_str()));
        if !dominated {
            result.push(dir.clone());
        }
        if result.len() >= 5 {
            break;
        }
    }
    result
}
