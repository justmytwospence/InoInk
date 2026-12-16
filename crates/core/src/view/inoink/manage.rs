//! Menus and operations for subscriptions, folders, tags, monitoring and offline downloads.
//! Everything ordinary stays out of the way: these live in secondary menus only.

use crate::context::Context;
use crate::device::CURRENT_DEVICE;
use inoink::store::FullText;
use crate::settings::{ButtonScheme, QueueTitles, RotationLock, SleepScreen};
use crate::view::inoink::actions::{InoInkEntry, SAVE_FAILED};
use crate::view::{EntryId, EntryKind};
use inoink::model::*;
use serde_json::json;

const CHUNK: usize = 10;

/// Splits a long list into pages with a trailing "More" entry.
pub fn paged(mut entries: Vec<EntryKind>) -> Vec<EntryKind> {
    if entries.len() <= CHUNK + 1 {
        return entries;
    }
    let rest = entries.split_off(CHUNK);
    entries.push(EntryKind::More(paged(rest)));
    entries
}

fn cmd(label: &str, e: InoInkEntry) -> EntryKind {
    EntryKind::Command(label.to_string(), EntryId::InoInk(e))
}

fn feed_menu(context: &Context, s: &inoink::store::Subscription, folders: &[String]) -> EntryKind {
    let mut move_entries = Vec::new();
    for f in folders {
        let inside = s.folders.contains(f);
        let entry = if inside {
            InoInkEntry::MoveFeed { feed: s.id.clone(), add: None, remove: Some(f.clone()) }
        } else {
            InoInkEntry::MoveFeed { feed: s.id.clone(), add: Some(f.clone()), remove: None }
        };
        move_entries.push(EntryKind::CheckBox(f.clone(), EntryId::InoInk(entry), inside));
    }
    move_entries.push(EntryKind::Separator);
    move_entries.push(cmd("New folder...", InoInkEntry::PromptNewFolderForFeed(s.id.clone())));
    let mode = context.inoink.store().and_then(|st| st.feed_full_text(&s.id).ok()).map_or(FullText::Auto, |f| f.mode);
    let choice = |label: &str, m: FullText| EntryKind::RadioButton(label.to_string(), EntryId::InoInk(InoInkEntry::SetFullText(s.id.clone(), m)), mode == m);
    EntryKind::SubMenu(
        s.title.clone(),
        vec![
            cmd("Rename...", InoInkEntry::PromptRenameFeed(s.id.clone())),
            EntryKind::SubMenu("Folders".into(), paged(move_entries)),
            EntryKind::SubMenu("Full text".into(), vec![choice("Automatic", FullText::Auto), choice("Always", FullText::Always), choice("Never", FullText::Never)]),
            cmd("Unfollow", InoInkEntry::Unsubscribe(s.id.clone())),
        ],
    )
}

/// Management: subscriptions, folders, monitoring and offline downloads.
pub fn manage_entries(context: &Context) -> Vec<EntryKind> {
    let mut entries = vec![cmd("Follow a feed...", InoInkEntry::Subscribe)];
    if let Some(store) = context.inoink.store() {
        let subs = store.subscriptions().unwrap_or_default();
        let mut folders: Vec<String> = subs.iter().flat_map(|s| s.folders.clone()).collect();
        folders.sort();
        folders.dedup();
        if !subs.is_empty() {
            let list = subs.iter().map(|s| feed_menu(context, s, &folders)).collect();
            entries.push(EntryKind::SubMenu("Feeds".into(), paged(list)));
        }
        if !folders.is_empty() {
            let list = folders
                .iter()
                .map(|f| {
                    let pinned = context.settings.inoink.pinned_folders.contains(f);
                    EntryKind::SubMenu(
                        f.clone(),
                        vec![
                            cmd("Rename...", InoInkEntry::PromptRenameFolder(f.clone())),
                            EntryKind::CheckBox("Keep offline".into(), EntryId::InoInk(InoInkEntry::PinFolder(f.clone(), !pinned)), pinned),
                            cmd("Delete folder", InoInkEntry::DeleteFolder(f.clone())),
                        ],
                    )
                })
                .collect();
            entries.push(EntryKind::SubMenu("Folders".into(), paged(list)));
        }
        let searches: Vec<_> = store.tags().unwrap_or_default().into_iter().filter(|t| t.kind == "active_search").collect();
        let mut mon = vec![cmd("New monitoring search...", InoInkEntry::PromptNewMonitoring)];
        for t in searches {
            let name = t.id.rsplit('/').next().unwrap_or("search").to_string();
            mon.push(EntryKind::SubMenu(name, vec![cmd("Delete", InoInkEntry::DeleteMonitoring(t.id.clone()))]));
        }
        entries.push(EntryKind::SubMenu("Monitoring".into(), paged(mon)));
    }
    entries
}

/// The main menu: status and the everyday actions first, then Settings, Manage and Status.
pub fn main_menu_entries(context: &Context) -> Vec<EntryKind> {
    let mut entries = Vec::new();
    if let Some(e) = context.inoink.provision_error.clone() {
        entries.push(EntryKind::Message(format!("Account setup failed: {e}"), None));
    }
    entries.push(EntryKind::Message(context.inoink.status_text(), None));
    if context.inoink.last_undo.is_some() {
        entries.push(cmd("Undo last change", InoInkEntry::UndoDone));
    }
    entries.push(cmd("Follow a feed...", InoInkEntry::Subscribe));
    entries.push(EntryKind::Separator);
    entries.push(EntryKind::SubMenu("Settings".into(), settings_entries(context)));
    entries.push(EntryKind::SubMenu("Manage".into(), manage_entries(context)));
    entries.push(EntryKind::SubMenu("Status".into(), status_entries(context)));
    entries.push(EntryKind::Separator);
    entries.push(EntryKind::Command("About InoInk".into(), EntryId::About));
    entries.push(EntryKind::Command("Quit".into(), EntryId::Quit));
    entries
}

/// Settings > Accounts: each service's state, with Test and Sign out.
pub fn accounts_entries(context: &Context) -> Vec<EntryKind> {
    use inoink::accounts::{self, Service};
    let msg = |s: String| EntryKind::Message(s, None);
    if context.inoink.sandbox {
        return vec![msg("Accounts are not used in the preview sandbox".into())];
    }
    let dir = &context.inoink.data_dir;
    let mut entries = Vec::new();
    for s in Service::ALL {
        let state = accounts::describe(dir, s);
        let mut sub = vec![msg(state.clone().unwrap_or_else(|| "Not set up".into()))];
        if state.is_some() {
            match s {
                Service::Inoreader => sub.push(msg(context.inoink.status_text())),
                Service::Karakeep => {
                    let (waiting, failed) = context.inoink.store().and_then(|st| st.share_counts().ok()).unwrap_or((0, 0));
                    sub.push(msg(format!("{waiting} waiting, {failed} failed")));
                }
            }
            sub.push(cmd("Test", InoInkEntry::TestAccount(s)));
            sub.push(cmd(if s == Service::Inoreader { "Sign out" } else { "Remove" }, InoInkEntry::SignOut(s)));
        }
        entries.push(EntryKind::SubMenu(s.name().into(), sub));
    }
    entries.push(EntryKind::Separator);
    entries.push(cmd("Set up from a phone...", InoInkEntry::PhoneSetup));
    entries
}

fn settings_entries(context: &Context) -> Vec<EntryKind> {
    let s = &context.settings.inoink;
    let radio = |label: &str, e: InoInkEntry, on: bool| EntryKind::RadioButton(label.to_string(), EntryId::InoInk(e), on);
    let mut entries = vec![
        EntryKind::SubMenu("Accounts".into(), accounts_entries(context)),
        EntryKind::SubMenu(
            "Previous and next titles".into(),
            vec![
                radio("Only at the end", InoInkEntry::SetQueueTitles(QueueTitles::WithBar), s.queue_titles == QueueTitles::WithBar),
                radio("Beside the progress line", InoInkEntry::SetQueueTitles(QueueTitles::Always), s.queue_titles == QueueTitles::Always),
            ],
        ),
    ];
    entries.push(EntryKind::SubMenu("Sleep screen".into(), sleep_screen_entries(context)));
    entries.push(EntryKind::SubMenu("Article sleep screen".into(), article_sleep_screen_entries(context)));
    entries.push(EntryKind::SubMenu("Automatic sync Wi-Fi".into(), wifi_policy_entries(context)));
    entries.push(EntryKind::SubMenu(
        "Offline storage".into(),
        [256u64, 512, 1024, 2048].iter().map(|b| EntryKind::RadioButton(format!("{b} MB"), EntryId::InoInk(InoInkEntry::CacheBudget(*b)), s.cache_budget_mb == *b)).collect(),
    ));
    entries.push(EntryKind::SubMenu(
        "Keep unread for".into(),
        [7i64, 30, 90].iter().map(|d| EntryKind::RadioButton(format!("{d} days"), EntryId::InoInk(InoInkEntry::UnreadDays(*d)), s.recent_unread_days == *d)).collect(),
    ));
    if CURRENT_DEVICE.has_page_turn_buttons() {
        let b = context.settings.button_scheme;
        entries.push(EntryKind::SubMenu(
            "Page-turn buttons".into(),
            vec![
                EntryKind::RadioButton(ButtonScheme::Natural.to_string(), EntryId::SetButtonScheme(ButtonScheme::Natural), b == ButtonScheme::Natural),
                EntryKind::RadioButton(ButtonScheme::Inverted.to_string(), EntryId::SetButtonScheme(ButtonScheme::Inverted), b == ButtonScheme::Inverted),
            ],
        ));
    }
    entries.push(rotation_menu(context, true));
    entries.push(EntryKind::CheckBox("Invert colors".into(), EntryId::ToggleInverted, context.fb.inverted()));
    entries.push(EntryKind::SubMenu("Inoreader API budget".into(), api_budget_entries(context)));
    entries
}

/// Settings > Sleep screen, with where the pictures go until there are some.
/// The Rotation menu: a fixed Portrait or Landscape (kept across articles and restarts), and on
/// models with a gyroscope Auto, plus Ignore in Settings. Without a gyroscope the orientation
/// shown is checked.
pub fn rotation_menu(context: &Context, settings: bool) -> EntryKind {
    use crate::device::Orientation;
    let lock = context.settings.rotation_lock;
    let gyro = CURRENT_DEVICE.has_gyroscope();
    let fixed = match lock {
        Some(RotationLock::Portrait) => Some(Orientation::Portrait),
        Some(RotationLock::Landscape) => Some(Orientation::Landscape),
        _ if !gyro => Some(CURRENT_DEVICE.orientation(context.display.rotation)),
        _ => None,
    };
    let radio = |label: &str, l: Option<RotationLock>, on: bool| EntryKind::RadioButton(label.into(), EntryId::SetRotationLock(l), on);
    let mut entries = Vec::new();
    if gyro {
        entries.push(radio("Auto", None, lock.is_none()));
        entries.push(EntryKind::Separator);
    }
    entries.push(radio("Portrait", Some(RotationLock::Portrait), fixed == Some(Orientation::Portrait)));
    entries.push(radio("Landscape", Some(RotationLock::Landscape), fixed == Some(Orientation::Landscape)));
    if gyro && settings {
        entries.push(radio("Ignore", Some(RotationLock::Current), lock == Some(RotationLock::Current)));
    }
    EntryKind::SubMenu("Rotation".into(), entries)
}

/// The rotation a lock asks for from `current`: unchanged when it already has the locked
/// orientation (either way up) or nothing is fixed.
pub fn locked_rotation(current: i8, lock: Option<RotationLock>) -> i8 {
    use crate::device::Orientation;
    let want = match lock {
        Some(RotationLock::Portrait) => Orientation::Portrait,
        Some(RotationLock::Landscape) => Orientation::Landscape,
        _ => return current,
    };
    if CURRENT_DEVICE.orientation(current) == want {
        current
    } else {
        CURRENT_DEVICE.from_canonical(if want == Orientation::Portrait { 0 } else { 1 })
    }
}

/// Whether the gyroscope may turn the screen to `n` under `lock`.
pub fn sensor_may_rotate(n: i8, lock: Option<RotationLock>) -> bool {
    use crate::device::Orientation;
    let o = CURRENT_DEVICE.orientation(n);
    match lock {
        None => true,
        Some(RotationLock::Current) => false,
        Some(RotationLock::Portrait) => o == Orientation::Portrait,
        Some(RotationLock::Landscape) => o == Orientation::Landscape,
    }
}

pub fn sleep_screen_entries(context: &Context) -> Vec<EntryKind> {
    let current = context.settings.inoink.sleep_screen;
    let mut entries: Vec<EntryKind> = SleepScreen::GENERAL
        .iter()
        .map(|&s| EntryKind::RadioButton(s.label().to_string(), EntryId::InoInk(InoInkEntry::SetSleepScreen(s)), s == current))
        .collect();
    push_picture_hint(context, &mut entries);
    entries
}

/// Settings > Article sleep screen: the same as always (the default), the magazine cover, or
/// any of the general choices, for when the Kobo sleeps with an article open.
pub fn article_sleep_screen_entries(context: &Context) -> Vec<EntryKind> {
    let current = context.settings.inoink.article_sleep_screen;
    let radio = |label: &str, s: Option<SleepScreen>| EntryKind::RadioButton(label.to_string(), EntryId::InoInk(InoInkEntry::SetArticleSleepScreen(s)), s == current);
    let mut entries = vec![radio("Same as general", None), radio(SleepScreen::Magazine.label(), Some(SleepScreen::Magazine))];
    entries.extend(SleepScreen::GENERAL.iter().map(|&s| radio(s.label(), Some(s))));
    push_picture_hint(context, &mut entries);
    entries
}

/// Where the pictures go, while the folder is empty.
fn push_picture_hint(context: &Context, entries: &mut Vec<EntryKind>) {
    let dir = crate::view::inoink::sleep::screensaver_dir(&context.inoink.data_dir);
    if crate::view::inoink::sleep::pictures(&dir).is_empty() {
        entries.push(EntryKind::Separator);
        entries.push(EntryKind::Message("For a picture, put PNG files in .adds/inoink/screensaver".into(), None));
    }
}

/// What a sync does while the Wi-Fi is off.
pub fn wifi_policy_entries(context: &Context) -> Vec<EntryKind> {
    use inoink::runtime::WifiPolicy;
    let p = context.settings.inoink.wifi_policy;
    let radio = |label: &str, v: WifiPolicy| EntryKind::RadioButton(label.to_string(), EntryId::InoInk(InoInkEntry::SetWifiPolicy(v)), p == v);
    vec![radio("Wait for Wi-Fi", WifiPolicy::Wait), radio("Turn on Wi-Fi to sync", WifiPolicy::TurnOn)]
}

/// Today's Inoreader request budget, as the server last reported it in its response headers.
pub fn api_budget_entries(context: &Context) -> Vec<EntryKind> {
    use inoink::api::{Quota, Zone};
    let msg = |s: String| EntryKind::Message(s, None);
    let store = context.inoink.store();
    let Some(json) = store.and_then(|s| s.get_meta("quota").ok().flatten()) else {
        return vec![msg("Not known until the first sync".into())];
    };
    let mut q = Quota::from_json(&json);
    let now = chrono::Local::now().timestamp();
    q.tick(now);
    let line = |name: &str, z: Zone| {
        let r = q.remaining(z);
        let used = q.used(z);
        let pct = if r.limit > 0 { (used as u64 * 100 / r.limit as u64).min(100) } else { 0 };
        format!("{name}: {used} of {} used ({pct}%)", r.limit)
    };
    let mut entries = vec![line("Reads", Zone::One), line("Writes", Zone::Two)].into_iter().map(msg).collect::<Vec<_>>();
    if q.remaining(Zone::One).estimated {
        entries.push(msg("Limits not reported yet: estimated".into()));
    }
    if let Some(until) = q.paused_until() {
        entries.push(msg(format!("Paused by Inoreader until {}", clock(until))));
    } else if let Some(t) = q.reset_at() {
        entries.push(msg(format!("Resets at {}", clock(t))));
    }
    entries.push(msg(format!("Automatic sync keeps {} reads for you", q.reserve(Zone::One))));
    if let Some(n) = store.and_then(|s| s.get_meta("last_sync_requests").ok().flatten()) {
        entries.push(msg(format!("Last sync used {n} request{}", if n == "1" { "" } else { "s" })));
    }
    entries
}

fn clock(t: i64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_opt(t, 0).single().map(|d| d.format("%H:%M").to_string()).unwrap_or_default()
}

fn status_entries(context: &Context) -> Vec<EntryKind> {
    let mut entries = vec![
        EntryKind::Message(context.inoink.status_text(), None),
        EntryKind::Message(format!("Changes waiting to send: {}", context.inoink.pending()), None),
    ];
    if let Some(q) = context.inoink.store().and_then(|s| s.get_meta("quota").ok().flatten()) {
        let mut q = inoink::api::Quota::from_json(&q);
        q.tick(chrono::Local::now().timestamp());
        let r1 = q.remaining(inoink::api::Zone::One);
        let r2 = q.remaining(inoink::api::Zone::Two);
        let est = if r1.estimated { " (estimated)" } else { "" };
        entries.push(EntryKind::Message(format!("Inoreader today: {} of {} reads, {} of {} writes left{est}", r1.remaining, r1.limit, r2.remaining, r2.limit), None));
    }
    let karakeep = if context.inoink.share.karakeep.is_none() {
        "Karakeep: not set up".to_string()
    } else {
        let (waiting, failed) = context.inoink.store().and_then(|s| s.share_counts().ok()).unwrap_or((0, 0));
        format!("Karakeep: {waiting} waiting, {failed} failed")
    };
    entries.push(EntryKind::Message(karakeep, None));
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "?".into());
    let exp = if CURRENT_DEVICE.is_experimental() { " (experimental)" } else { "" };
    entries.push(EntryKind::Message(
        format!("Device: {}{exp} ({}, {}), firmware {}", CURRENT_DEVICE.model, env("PRODUCT"), env("PLATFORM"), env("FIRMWARE_VERSION")),
        None,
    ));
    entries.push(EntryKind::Message(format!("Version {}", inoink::VERSION), None));
    entries
}

/// Applies a management entry that changes data. Returns a user-facing message on success.
pub fn apply(context: &mut Context, entry: &InoInkEntry, prompt_text: Option<&str>) -> Result<Option<String>, String> {
    let enqueue = |context: &mut Context, kind: &str, payload: serde_json::Value| -> Result<(), String> {
        let store = context.inoink.store_mut().ok_or(SAVE_FAILED)?;
        store.enqueue_org(kind, &payload.to_string()).map_err(|_| SAVE_FAILED.to_string())?;
        context.inoink.changed();
        Ok(())
    };
    match entry {
        InoInkEntry::Subscribe => {
            let feed = prompt_text.unwrap_or("").trim();
            if feed.is_empty() {
                return Err("Enter the address of a feed or site".into());
            }
            enqueue(context, "quickadd", json!({"feed": feed}))?;
            Ok(Some("Feed subscription queued. It appears after a successful sync.".into()))
        }
        InoInkEntry::SaveWebPage(url) => {
            enqueue(context, "save_web_page", json!({"url": url}))?;
            Ok(Some("Page queued for Read later. It will be saved when connected.".into()))
        }
        InoInkEntry::PromptRenameFeed(feed) => {
            let t = prompt_text.unwrap_or("").trim();
            if t.is_empty() {
                return Err("Enter a name".into());
            }
            enqueue(context, "subscription_edit", json!({"action": "edit", "stream": feed, "title": t}))?;
            Ok(None)
        }
        InoInkEntry::MoveFeed { feed, add, remove } => {
            enqueue(context, "subscription_edit", json!({"action": "edit", "stream": feed, "add_folder": add, "remove_folder": remove}))?;
            Ok(None)
        }
        InoInkEntry::PromptNewFolderForFeed(feed) => {
            let t = prompt_text.unwrap_or("").trim();
            if t.is_empty() || t.contains('/') {
                return Err("Enter a folder name".into());
            }
            enqueue(context, "subscription_edit", json!({"action": "edit", "stream": feed, "add_folder": t}))?;
            Ok(None)
        }
        InoInkEntry::ConfirmUnsubscribe(feed) => {
            enqueue(context, "subscription_edit", json!({"action": "unsubscribe", "stream": feed}))?;
            Ok(Some("Unfollowed. Its articles stay until removed.".into()))
        }
        InoInkEntry::PromptRenameFolder(folder) => {
            let t = prompt_text.unwrap_or("").trim();
            if t.is_empty() || t.contains('/') {
                return Err("Enter a folder name".into());
            }
            enqueue(context, "rename_tag", json!({"source": StreamId::label(folder).0, "dest": t}))?;
            Ok(None)
        }
        InoInkEntry::ConfirmDeleteFolder(folder) => {
            enqueue(context, "disable_tag", json!({"stream": StreamId::label(folder).0}))?;
            Ok(Some("Folder deleted. Its feeds are kept.".into()))
        }
        InoInkEntry::PinFolder(folder, pin) => {
            let pins = &mut context.settings.inoink.pinned_folders;
            pins.retain(|f| f != folder);
            if *pin {
                pins.push(folder.clone());
            }
            Ok(None)
        }
        InoInkEntry::PromptNewMonitoring => {
            let t = prompt_text.unwrap_or("").trim();
            if t.is_empty() {
                return Err("Enter words to watch for".into());
            }
            enqueue(context, "active_search_create", json!({"term": t, "filter_type": "public", "search_filters": "all", "search_match": "all_words"}))?;
            Ok(Some("Monitoring search requested.".into()))
        }
        InoInkEntry::ConfirmDeleteMonitoring(id) => {
            enqueue(context, "active_search_delete", json!({"id": id}))?;
            Ok(None)
        }
        InoInkEntry::CacheBudget(mb) => {
            context.settings.inoink.cache_budget_mb = *mb;
            Ok(Some(format!("Offline storage: {mb} MB (applies after InoInk restarts)")))
        }
        InoInkEntry::UnreadDays(d) => {
            context.settings.inoink.recent_unread_days = *d;
            Ok(None)
        }
        InoInkEntry::SetSleepScreen(s) => {
            context.settings.inoink.sleep_screen = *s;
            context.inoink.settings.sleep_screen = *s;
            Ok(None)
        }
        InoInkEntry::SetArticleSleepScreen(s) => {
            context.settings.inoink.article_sleep_screen = *s;
            context.inoink.settings.article_sleep_screen = *s;
            Ok(None)
        }
        InoInkEntry::SetWifiPolicy(p) => {
            context.settings.inoink.wifi_policy = *p;
            context.inoink.settings.wifi_policy = *p;
            context.inoink.submit(inoink::runtime::Command::SetWifiPolicy(*p));
            Ok(None)
        }
        InoInkEntry::SetFullText(feed, mode) => {
            let store = context.inoink.store().ok_or(SAVE_FAILED)?;
            store.set_full_text_mode(feed, *mode).map_err(|_| SAVE_FAILED.to_string())?;
            // The radio button shows the new choice.
            Ok(None)
        }
        _ => Ok(None),
    }
}
