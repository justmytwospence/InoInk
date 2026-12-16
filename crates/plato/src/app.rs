use std::fs::File;
use std::env;
use std::thread;
use std::process::Command;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use plato_core::anyhow::{Error, Context as ResultExt, format_err};
use plato_core::chrono::Local;
use plato_core::framebuffer::{Framebuffer, KoboFramebuffer1, KoboFramebuffer2, UpdateMode};
use plato_core::view::{View, Event, EntryId, EntryKind, ViewId, AppCmd, RenderData, RenderQueue, UpdateData};
use plato_core::view::{handle_event, process_render_queue, wait_for_all};
use plato_core::view::common::{locate, locate_by_id, transfer_notifications, overlapping_rectangle};
use plato_core::view::common::{toggle_input_history_menu, toggle_keyboard_layout_menu};
use plato_core::view::inoink::light_panel::LightPanel;
use plato_core::view::inoink::web_page::{apply_page_event, begin_page, web_history_prune_indices, PageView};
use plato_core::view::menu::{Menu, MenuKind};
use plato_core::view::dictionary::Dictionary as DictionaryApp;
use plato_core::view::calculator::Calculator;
use plato_core::view::touch_events::TouchEvents;
use plato_core::view::rotation_values::RotationValues;
use plato_core::document::sys_info_as_html;
use plato_core::input::{DeviceEvent, PowerSource, ButtonCode, ButtonStatus, VAL_RELEASE, VAL_PRESS};
use plato_core::input::{raw_events, device_events, usb_events, display_rotate_event, button_scheme_event};
use plato_core::gesture::{GestureEvent, gesture_events};
use plato_core::helpers::{load_toml, save_toml};
use plato_core::settings::{ButtonScheme, Settings, settings_path, RotationLock, IntermKind};
use plato_core::frontlight::{Frontlight, StandardFrontlight, NaturalFrontlight, PremixedFrontlight};
use plato_core::frontlight::edge_slide::EdgeSlide;
use plato_core::lightsensor::{LightSensor, KoboLightSensor};
use plato_core::battery::{Battery, KoboBattery};
use plato_core::geom::{Rectangle, DiagDir, Region};
use plato_core::view::inoink::home::InoInkHome;
use plato_core::view::inoink::manage;
use plato_core::view::inoink::actions::{open_article, open_document, OpenResult};
use plato_core::view::inoink::image_view::ImageView;
use plato_core::view::inoink::state::InoInk;
use plato_core::inoink::runtime::Lifecycle;
use plato_core::view::reader::Reader;
use plato_core::view::dialog::Dialog;
use plato_core::view::intermission::Intermission;
use plato_core::view::notification::show_notification;
use plato_core::device::{CURRENT_DEVICE, FrontlightKind};
use plato_core::startup_check;
use plato_core::font::Fonts;
use plato_core::rtc::Rtc;
use plato_core::context::Context;

pub const APP_NAME: &str = "InoInk";
const FB_DEVICE: &str = "/dev/fb0";
const RTC_DEVICE: &str = "/dev/rtc0";
const TOUCH_INPUTS: [&str; 5] = ["/dev/input/by-path/platform-2-0010-event",
                                 "/dev/input/by-path/platform-1-0038-event",
                                 "/dev/input/by-path/platform-1-0010-event",
                                 "/dev/input/by-path/platform-0-0010-event",
                                 "/dev/input/event1"];
const BUTTON_INPUTS: [&str; 4] = ["/dev/input/by-path/platform-gpio-keys-event",
                                  "/dev/input/by-path/platform-ntx_event0-event",
                                  "/dev/input/by-path/platform-mxckpd-event",
                                  "/dev/input/event0"];
const POWER_INPUTS: [&str; 3] = ["/dev/input/by-path/platform-bd71828-pwrkey.6.auto-event",
                                 "/dev/input/by-path/platform-bd71828-pwrkey.4.auto-event",
                                 "/dev/input/by-path/platform-bd71828-pwrkey-event"];

const KOBO_UPDATE_BUNDLE: &str = "/mnt/onboard/.kobo/KoboRoot.tgz";

const CLOCK_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const BATTERY_REFRESH_INTERVAL: Duration = Duration::from_secs(299);
const AUTO_SUSPEND_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const SUSPEND_WAIT_DELAY: Duration = Duration::from_secs(15);
const PREPARE_SUSPEND_WAIT_DELAY: Duration = Duration::from_secs(3);

struct Task {
    id: TaskId,
    _chan: Receiver<()>,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum TaskId {
    CheckBattery,
    PrepareSuspend,
    Suspend,
}

struct HistoryItem {
    view: Box<dyn View>,
    rotation: i8,
    monochrome: bool,
    dithered: bool,
}

/// Starts with the light the Kobo was using; the launcher reads it before Nickel stops.
fn inherit_frontlight(settings: &mut Settings) {
    let parse = |name: &str| env::var(name).ok().and_then(|v| v.trim().parse::<f32>().ok());
    let white = parse("INOINK_FL_WHITE");
    let color = parse("INOINK_FL_COLOR");
    if let Some(v) = white {
        if v > 0.0 {
            settings.frontlight = true;
            settings.frontlight_levels.intensity = v.clamp(0.0, 100.0);
        } else {
            settings.frontlight = false;
        }
    }
    if CURRENT_DEVICE.frontlight_kind() == FrontlightKind::Premixed {
        if let Some(raw) = color {
            let raw = raw.clamp(0.0, 10.0);
            let level = if CURRENT_DEVICE.mark() != 8 { 10.0 - raw } else { raw };
            settings.frontlight_levels.warmth = level * 10.0;
        }
    }
    eprintln!("frontlight: inherited intensity {:?} warmth {:?}", white, color);
}

fn build_context(mut fb: Box<dyn Framebuffer>, hub: &Sender<Event>, started: Instant) -> Result<Context, Error> {
    let rtc = Rtc::new(RTC_DEVICE)
                  .map_err(|e| eprintln!("Can't open RTC device: {:#}.", e))
                  .ok();
    let path = settings_path();
    let path = path.as_path();
    let mut settings = if path.exists() {
        load_toml::<Settings, _>(path).context("can't load settings")?
    } else {
        Default::default()
    };

    if let Some(dir) = env::var_os("INOINK_DATA") {
        settings.inoink.data_dir = dir.into();
    }
    // Fonts first, so the opening screen shows while the database opens and the rest starts.
    let mut fonts = Fonts::load().context("can't load fonts")?;
    show_opening_screen(fb.as_mut(), &mut fonts);
    log_startup("opening screen shown", started);

    // The network is not up yet: the worker waits for the Wi-Fi to get an address (NetUp).
    let inoink = InoInk::open_with(&settings.inoink, hub.clone(), true, false).map_err(|e| format_err!("{}", e))?;
    log_startup("database open", started);

    let battery = Box::new(KoboBattery::new().context("can't create battery")?) as Box<dyn Battery>;

    let lightsensor = if CURRENT_DEVICE.has_lightsensor() {
        Box::new(KoboLightSensor::new().context("can't create light sensor")?) as Box<dyn LightSensor>
    } else {
        Box::new(0u16) as Box<dyn LightSensor>
    };

    plato_core::settings::migrate_time_format(&mut settings);
    inherit_frontlight(&mut settings);
    let levels = settings.frontlight_levels;
    // A missing or unexpected light driver must not stop the app: it runs without light control.
    let frontlight: Box<dyn Frontlight> = if !CURRENT_DEVICE.has_frontlight() {
        Box::new(levels)
    } else {
        let made: Result<Box<dyn Frontlight>, Error> = match CURRENT_DEVICE.frontlight_kind() {
            FrontlightKind::Standard => StandardFrontlight::new(levels.intensity).map(|f| Box::new(f) as Box<dyn Frontlight>),
            FrontlightKind::Natural => NaturalFrontlight::new(levels.intensity, levels.warmth).map(|f| Box::new(f) as Box<dyn Frontlight>),
            FrontlightKind::Premixed => PremixedFrontlight::new(levels.intensity, levels.warmth).map(|f| Box::new(f) as Box<dyn Frontlight>),
        };
        made.unwrap_or_else(|e| {
            eprintln!("frontlight: unavailable ({e:#}); running without light control");
            Box::new(levels)
        })
    };

    Ok(Context::new(fb, rtc, inoink, settings,
                    fonts, battery, frontlight, lightsensor))
}

/// Confirms the launch at once: a full-screen "Opening InoInk" until the list is ready. The
/// refresh runs on the display controller while startup continues.
fn show_opening_screen(fb: &mut dyn Framebuffer, fonts: &mut Fonts) {
    let interm = Intermission::with_text(fb.rect(), "Opening InoInk".to_string());
    interm.render(fb, *interm.rect(), fonts);
    fb.update(interm.rect(), UpdateMode::Full).ok();
}

/// One `startup:` line in the log: how long after launch a step finished.
fn log_startup(step: &str, started: Instant) {
    eprintln!("startup: {step} at {} ms", started.elapsed().as_millis());
}

fn schedule_task(id: TaskId, event: Event, delay: Duration, hub: &Sender<Event>, tasks: &mut Vec<Task>) {
    let (ty, ry) = mpsc::channel();
    let hub2 = hub.clone();
    tasks.retain(|task| task.id != id);
    tasks.push(Task { id, _chan: ry });
    thread::spawn(move || {
        thread::sleep(delay);
        if ty.send(()).is_ok() {
            hub2.send(event).ok();
        }
    });
}

fn resume(id: TaskId, tasks: &mut Vec<Task>, view: &mut dyn View, hub: &Sender<Event>, rq: &mut RenderQueue, context: &mut Context) {
    if id == TaskId::Suspend {
        tasks.retain(|task| task.id != TaskId::Suspend);
        if context.settings.frontlight {
            let levels = context.settings.frontlight_levels;
            context.frontlight.set_warmth(levels.warmth);
            context.frontlight.set_intensity(levels.intensity);
        }
        if context.settings.wifi {
            Command::new("scripts/wifi-enable.sh")
                    .status()
                    .ok();
            watch_network(hub);
        }
        context.inoink.lifecycle(Lifecycle::Resume);
    }
    if id == TaskId::Suspend || id == TaskId::PrepareSuspend {
        tasks.retain(|task| task.id != TaskId::PrepareSuspend);
        if let Some(index) = locate::<Intermission>(view) {
            let rect = *view.child(index).rect();
            view.children_mut().remove(index);
            rq.add(RenderData::expose(rect, UpdateMode::Full));
        }
        hub.send(Event::ClockTick).ok();
        hub.send(Event::BatteryTick).ok();
    }
}

fn power_off(view: &mut dyn View, history: &mut Vec<HistoryItem>, updating: &mut Vec<UpdateData>, context: &mut Context) {
    let (tx, _rx) = mpsc::channel();
    view.handle_event(&Event::Back, &tx, &mut VecDeque::new(), &mut RenderQueue::new(), context);
    while let Some(mut item) = history.pop() {
        item.view.handle_event(&Event::Back, &tx, &mut VecDeque::new(), &mut RenderQueue::new(), context);
    }
    let interm = Intermission::new(context.fb.rect(), IntermKind::PowerOff, context);
    wait_for_all(updating, context);
    interm.render(context.fb.as_mut(), *interm.rect(), &mut context.fonts);
    context.fb.update(interm.rect(), UpdateMode::Full).ok();
}

fn mediatek() -> bool {
    std::env::var("PLATFORM").as_deref() == Ok("mt8113t-ntx")
}

/// Confirms Quit at once with a full-screen message, after leaving every view so open articles
/// save their position.
fn show_quit_screen(view: &mut dyn View, history: &mut Vec<HistoryItem>, updating: &mut Vec<UpdateData>, context: &mut Context) {
    let (tx, _rx) = mpsc::channel();
    view.handle_event(&Event::Back, &tx, &mut VecDeque::new(), &mut RenderQueue::new(), context);
    while let Some(mut item) = history.pop() {
        item.view.handle_event(&Event::Back, &tx, &mut VecDeque::new(), &mut RenderQueue::new(), context);
    }
    let interm = Intermission::with_text(context.fb.rect(), "Closing InoInk".to_string());
    wait_for_all(updating, context);
    interm.render(context.fb.as_mut(), *interm.rect(), &mut context.fonts);
    context.fb.update(interm.rect(), UpdateMode::Full).ok();
}

/// Waits for the Wi-Fi to get an address, then reports the network as up. The Kobo's DHCP
/// script does not always announce it, and syncing waits for that signal.
fn watch_network(tx: &Sender<Event>) {
    let tx = tx.clone();
    thread::spawn(move || {
        for _ in 0..90 {
            thread::sleep(Duration::from_secs(1));
            let ip = Command::new("scripts/ip.sh").output()
                             .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                             .unwrap_or_default();
            if ip.split('.').count() == 4 {
                eprintln!("network: address {}", ip);
                tx.send(Event::Device(DeviceEvent::NetUp)).ok();
                return;
            }
        }
        eprintln!("network: no address after 90 s");
        let _ = Command::new("sh").arg("-c")
            .arg("echo \"INTERFACE=$INTERFACE WIFI_MODULE=$WIFI_MODULE PLATFORM=$PLATFORM\"; \
                  ls /sys/class/net; ifconfig 2>&1; ps | grep -E 'wpa_supplicant|udhcpc|dhcpcd' | grep -v grep; \
                  wpa_cli -i \"${INTERFACE:-wlan0}\" status 2>&1; wpa_cli -i \"${INTERFACE:-wlan0}\" list_networks 2>&1 | cut -c1-60; \
                  grep -c '^network=' /etc/wpa_supplicant/wpa_supplicant.conf 2>&1") 
            .status();
    });
}

/// The user switches the Wi-Fi: it is theirs from now on, even when a sync had turned it on.
fn set_wifi(enable: bool, context: &mut Context, tx: &Sender<Event>) {
    context.wifi_for_sync = false;
    switch_wifi(enable, context, tx);
}

/// A sync asks for the Wi-Fi (a tapped one, or any with "Turn on Wi-Fi to sync") or is done with it. InoInk turns it on
/// only when it is off, and off again only when it turned it on for a sync.
fn wifi_for_sync(enable: bool, context: &mut Context, tx: &Sender<Event>) {
    if enable && !context.settings.wifi && !context.shared {
        eprintln!("wifi: on for a sync");
        context.wifi_for_sync = true;
        switch_wifi(true, context, tx);
    } else if !enable && context.wifi_for_sync {
        eprintln!("wifi: off after the sync");
        context.wifi_for_sync = false;
        switch_wifi(false, context, tx);
    }
}

fn switch_wifi(enable: bool, context: &mut Context, tx: &Sender<Event>) {
    if context.settings.wifi == enable {
        return;
    }
    context.settings.wifi = enable;
    if context.settings.wifi {
        tx.send(Event::NetworkChanged).ok();
        Command::new("scripts/wifi-enable.sh")
                .status()
                .ok();
        watch_network(tx);
    } else {
        Command::new("scripts/wifi-disable.sh")
                .status()
                .ok();
        context.online = false;
        context.inoink.lifecycle(Lifecycle::NetworkDown);
        tx.send(Event::NetworkChanged).ok();
    }
}

#[derive(PartialEq)]
enum ExitStatus {
    Quit,
    Reboot,
    PowerOff,
}

pub fn run() -> Result<(), Error> {
    let started = Instant::now();
    let mut inactive_since = Instant::now();
    let mut exit_status = ExitStatus::Quit;

    let mut fb: Box<dyn Framebuffer> = if CURRENT_DEVICE.mark() != 8 {
        Box::new(KoboFramebuffer1::new(FB_DEVICE).context("can't create framebuffer")?)
    } else {
        Box::new(KoboFramebuffer2::new(FB_DEVICE).context("can't create framebuffer")?)
    };

    let initial_rotation = CURRENT_DEVICE.transformed_rotation(fb.rotation());
    let startup_rotation = CURRENT_DEVICE.startup_rotation();
    if !CURRENT_DEVICE.has_gyroscope() && initial_rotation != startup_rotation {
        fb.set_rotation(startup_rotation).ok();
    }

    let (tx, rx) = mpsc::channel();
    let mut context = build_context(fb, &tx, started).context("can't build context")?;

    // A fixed orientation chosen earlier applies before the first screen and touch.
    let locked = manage::locked_rotation(context.display.rotation, context.settings.rotation_lock);
    if locked != context.display.rotation {
        if let Ok(dims) = context.fb.set_rotation(locked) {
            context.display.rotation = locked;
            context.display.dims = dims;
        }
    }

    context.plugged = context.battery.status().is_ok_and(|v| v[0].is_wired());

    context.load_dictionaries();
    context.load_keyboard_layouts();

    let mut paths = Vec::new();
    for ti in &TOUCH_INPUTS {
        if Path::new(ti).exists() {
            paths.push(ti.to_string());
            break;
        }
    }
    for bi in &BUTTON_INPUTS {
        if Path::new(bi).exists() {
            paths.push(bi.to_string());
            break;
        }
    }
    for pi in &POWER_INPUTS {
        if Path::new(pi).exists() {
            paths.push(pi.to_string());
            break;
        }
    }

    let (raw_sender, raw_receiver) = raw_events(paths);
    let touch_screen = gesture_events(device_events(raw_receiver, context.display, context.settings.button_scheme));
    let usb_port = usb_events();

    let tx2 = tx.clone();

    thread::spawn(move || {
        while let Ok(evt) = touch_screen.recv() {
            tx2.send(evt).ok();
        }
    });

    let tx3 = tx.clone();
    thread::spawn(move || {
        while let Ok(evt) = usb_port.recv() {
            tx3.send(Event::Device(evt)).ok();
        }
    });

    let tx4 = tx.clone();
    thread::spawn(move || {
        loop {
            thread::sleep(CLOCK_REFRESH_INTERVAL);
            tx4.send(Event::ClockTick).ok();
        }
    });

    let tx5 = tx.clone();
    thread::spawn(move || {
        loop {
            thread::sleep(BATTERY_REFRESH_INTERVAL);
            tx5.send(Event::BatteryTick).ok();
        }
    });

    if context.settings.auto_suspend > 0.0 {
        let tx6 = tx.clone();
        thread::spawn(move || {
            loop {
                thread::sleep(AUTO_SUSPEND_REFRESH_INTERVAL);
                tx6.send(Event::MightSuspend).ok();
            }
        });
    }

    context.fb.set_inverted(context.settings.inverted);

    // Start with the Wi-Fi state the Kobo had (the launcher reads it); the top-bar icon toggles it.
    let wifi = env::var("INOINK_WIFI").ok().map(|v| v.trim() == "1").unwrap_or(context.settings.wifi);
    eprintln!("wifi: starting {}", if wifi { "on" } else { "off" });
    context.settings.wifi = wifi;
    if context.settings.wifi {
        Command::new("scripts/wifi-enable.sh").status().ok();
        watch_network(&tx);
    } else if !mediatek() {
        Command::new("scripts/wifi-disable.sh").status().ok();
    }
    // On MediaTek Kobos the Wi-Fi chip is left alone while it is off: its drivers are the Kobo
    // interface's, which reloads them when it restarts (koreader/koreader#12739).

    if context.settings.frontlight {
        let levels = context.settings.frontlight_levels;
        context.frontlight.set_warmth(levels.warmth);
        context.frontlight.set_intensity(levels.intensity);
    } else {
        context.frontlight.set_intensity(0.0);
        context.frontlight.set_warmth(0.0);
    }

    let mut edge_slide = EdgeSlide::default();
    let mut tasks: Vec<Task> = Vec::new();
    let mut history: Vec<HistoryItem> = Vec::new();
    let mut rq = RenderQueue::new();
    log_startup("Wi-Fi and devices ready", started);
    let mut view: Box<dyn View> = Box::new(InoInkHome::new(context.fb.rect(), &tx, &mut rq, &mut context));
    log_startup("list built", started);
    let mut first_frame = true;

    let mut updating = Vec::new();
    let current_dir = env::current_dir()?;

    println!("{} is running on a Kobo {}.", APP_NAME,
                                            CURRENT_DEVICE.model);
    if CURRENT_DEVICE.is_experimental() {
        println!("This model is experimental: its Linux kernel is older than InoInk's toolchain supports.");
    }
    println!("The framebuffer resolution is {} by {}.", context.fb.rect().width(),
                                                        context.fb.rect().height());

    let mut bus = VecDeque::with_capacity(4);

    // Start-up self-check: a one-time page on an untested model or firmware, and the launcher's
    // note when it started the previous release because the active one is damaged.
    if let Some(html) = startup_check::device_notice(&context.settings.inoink.data_dir) {
        tx.send(Event::OpenHtml(html, None)).ok();
    }
    if let Some(note) = startup_check::launcher_notice() {
        eprintln!("launcher: {note}");
        show_notification(view.as_mut(), note, &tx, &mut rq, &mut context);
    }

    schedule_task(TaskId::CheckBattery, Event::CheckBattery,
                  BATTERY_REFRESH_INTERVAL, &tx, &mut tasks);
    tx.send(Event::WakeUp).ok();

    while let Ok(evt) = rx.recv() {
        let previous_page = view.downcast_ref::<PageView>().map(View::id);
        match evt {
            Event::Device(de) => {
                if let DeviceEvent::Finger { id, status, position, .. } = de {
                    if CURRENT_DEVICE.has_frontlight() && !context.shared && !context.covered {
                        let intensity = context.frontlight.levels().intensity;
                        if let Some(v) = edge_slide.feed(id, status, position, context.fb.rect(), intensity) {
                            if !context.settings.frontlight {
                                context.set_frontlight(true);
                            }
                            context.frontlight.set_intensity(v);
                        }
                    }
                }
                match de {
                    DeviceEvent::Button { code: ButtonCode::Power, status: ButtonStatus::Released, .. } => {
                        if context.shared || context.covered {
                            continue;
                        }

                        if tasks.iter().any(|task| task.id == TaskId::PrepareSuspend) {
                            resume(TaskId::PrepareSuspend, &mut tasks, view.as_mut(), &tx, &mut rq, &mut context);
                        } else if tasks.iter().any(|task| task.id == TaskId::Suspend) {
                            resume(TaskId::Suspend, &mut tasks, view.as_mut(), &tx, &mut rq, &mut context);
                        } else {
                            view.handle_event(&Event::Suspend, &tx, &mut bus, &mut rq, &mut context);
                            let interm = Intermission::for_view(context.fb.rect(), IntermKind::Suspend, view.as_ref(), &mut context);
                            rq.add(RenderData::new(interm.id(), *interm.rect(), UpdateMode::Full));
                            schedule_task(TaskId::PrepareSuspend, Event::PrepareSuspend,
                                          PREPARE_SUSPEND_WAIT_DELAY, &tx, &mut tasks);
                            view.children_mut().push(Box::new(interm) as Box<dyn View>);
                        }
                    },
                    DeviceEvent::Button { code: ButtonCode::Light, status: ButtonStatus::Pressed, .. } => {
                        tx.send(Event::ToggleFrontlight).ok();
                    },
                    DeviceEvent::CoverOn => {
                        if context.covered {
                           continue;
                        }

                        context.covered = true;

                        if !context.settings.sleep_cover || context.shared ||
                           tasks.iter().any(|task| task.id == TaskId::PrepareSuspend ||
                                                   task.id == TaskId::Suspend) {
                            continue;
                        }

                        view.handle_event(&Event::Suspend, &tx, &mut bus, &mut rq, &mut context);
                        let interm = Intermission::for_view(context.fb.rect(), IntermKind::Suspend, view.as_ref(), &mut context);
                        rq.add(RenderData::new(interm.id(), *interm.rect(), UpdateMode::Full));
                        schedule_task(TaskId::PrepareSuspend, Event::PrepareSuspend,
                                      PREPARE_SUSPEND_WAIT_DELAY, &tx, &mut tasks);
                        view.children_mut().push(Box::new(interm) as Box<dyn View>);
                    },
                    DeviceEvent::CoverOff => {
                        if !context.covered {
                           continue;
                        }

                        context.covered = false;

                        if context.shared || !context.settings.sleep_cover {
                            continue;
                        }

                        if tasks.iter().any(|task| task.id == TaskId::PrepareSuspend) {
                            resume(TaskId::PrepareSuspend, &mut tasks, view.as_mut(), &tx, &mut rq, &mut context);
                        } else if tasks.iter().any(|task| task.id == TaskId::Suspend) {
                            resume(TaskId::Suspend, &mut tasks, view.as_mut(), &tx, &mut rq, &mut context);
                        }
                    },
                    DeviceEvent::NetUp => {
                        if tasks.iter().any(|task| task.id == TaskId::PrepareSuspend ||
                                                   task.id == TaskId::Suspend) {
                            continue;
                        }
                        // Both our own watcher and the DHCP script announce the network.
                        if context.online {
                            continue;
                        }
                        // Shown as the Wi-Fi icon in the top bar, not a notification.
                        context.online = true;
                        context.inoink.lifecycle(Lifecycle::NetworkUp);
                        tx.send(Event::NetworkChanged).ok();
                        if view.is::<InoInkHome>() {
                            view.handle_event(&evt, &tx, &mut bus, &mut rq, &mut context);
                        } else if let Some(entry) = history.get_mut(0).filter(|entry| entry.view.is::<InoInkHome>()) {
                            let (tx, _rx) = mpsc::channel();
                            entry.view.handle_event(&evt, &tx, &mut VecDeque::new(), &mut RenderQueue::new(), &mut context);
                        }
                    },
                    DeviceEvent::Plug(power_source) => {
                        if context.plugged {
                            continue;
                        }

                        context.plugged = true;

                        tasks.retain(|task| task.id != TaskId::CheckBattery);

                        if context.covered {
                            continue;
                        }

                        match power_source {
                            PowerSource::Wall => {
                                if tasks.iter().any(|task| task.id == TaskId::Suspend) {
                                    continue;
                                }
                            },
                            PowerSource::Host => {
                                if tasks.iter().any(|task| task.id == TaskId::PrepareSuspend) {
                                    resume(TaskId::PrepareSuspend, &mut tasks, view.as_mut(), &tx, &mut rq, &mut context);
                                } else if tasks.iter().any(|task| task.id == TaskId::Suspend) {
                                    resume(TaskId::Suspend, &mut tasks, view.as_mut(), &tx, &mut rq, &mut context);
                                }

                                // Sharing the storage from here is not safe: Plato's script unmounts it
                                // lazily while files are still open, and both sides then write to it.
                                // The Kobo's own interface shares it properly.
                                show_notification(view.as_mut(), "To connect to a computer, quit InoInk first (menu, Quit).".to_string(),
                                                              &tx, &mut rq, &mut context);

                                inactive_since = Instant::now();
                            },
                        }

                        tx.send(Event::BatteryTick).ok();
                    },
                    DeviceEvent::Unplug(..) => {
                        if !context.plugged {
                            continue;
                        }

                        if context.shared {
                            context.shared = false;
                            Command::new("scripts/usb-disable.sh").status().ok();
                            env::set_current_dir(&current_dir)
                                .map_err(|e| eprintln!("Can't set current directory to {}: {:#}.", current_dir.display(), e))
                                .ok();
                            let path = settings_path();
                            if let Ok(settings) = load_toml::<Settings, _>(path.as_path())
                                                            .map_err(|e| eprintln!("Can't load settings: {:#}.", e)) {
                                context.settings = settings;
                            }
                            if context.settings.wifi {
                                Command::new("scripts/wifi-enable.sh")
                                        .status()
                                        .ok();
                            }
                            if context.settings.frontlight {
                                let levels = context.settings.frontlight_levels;
                                context.frontlight.set_warmth(levels.warmth);
                                context.frontlight.set_intensity(levels.intensity);
                            }
                            if let Some(index) = locate::<Intermission>(view.as_ref()) {
                                let rect = *view.child(index).rect();
                                view.children_mut().remove(index);
                                rq.add(RenderData::expose(rect, UpdateMode::Full));
                            }
                            if Path::new(KOBO_UPDATE_BUNDLE).exists() {
                                tx.send(Event::Select(EntryId::Reboot)).ok();
                            }
                            context.inoink.usb_unshare();
                            view.handle_event(&Event::Reseed, &tx, &mut bus, &mut rq, &mut context);
                        } else {
                            context.plugged = false;
                            schedule_task(TaskId::CheckBattery, Event::CheckBattery,
                                          BATTERY_REFRESH_INTERVAL, &tx, &mut tasks);
                            if tasks.iter().any(|task| task.id == TaskId::Suspend) {
                                if !context.covered {
                                    resume(TaskId::Suspend, &mut tasks, view.as_mut(), &tx, &mut rq, &mut context);
                                }
                            } else {
                                tx.send(Event::BatteryTick).ok();
                            }
                        }
                    },
                    DeviceEvent::RotateScreen(n) => {
                        if context.shared || tasks.iter().any(|task| task.id == TaskId::PrepareSuspend ||
                                                                     task.id == TaskId::Suspend) {
                            continue;
                        }

                        if view.is::<RotationValues>() {
                            println!("Gyro rotation: {}", n);
                        }

                        if !manage::sensor_may_rotate(n, context.settings.rotation_lock) {
                            continue;
                        }

                        tx.send(Event::Select(EntryId::Rotate(n))).ok();
                    },
                    DeviceEvent::UserActivity if context.settings.auto_suspend > 0.0 => {
                        inactive_since = Instant::now();
                    },
                    _ => {
                        handle_event(view.as_mut(), &evt, &tx, &mut bus, &mut rq, &mut context);
                    }
                }
            },
            Event::CheckBattery => {
                schedule_task(TaskId::CheckBattery, Event::CheckBattery,
                              BATTERY_REFRESH_INTERVAL, &tx, &mut tasks);
                if tasks.iter().any(|task| task.id == TaskId::PrepareSuspend ||
                                           task.id == TaskId::Suspend) {
                    continue;
                }
                if let Ok(v) = context.battery.capacity().map(|v| v[0]) {
                    if v < context.settings.battery.power_off {
                        power_off(view.as_mut(), &mut history, &mut updating, &mut context);
                        exit_status = ExitStatus::PowerOff;
                        break;
                    } else if v < context.settings.battery.warn {
                        show_notification(view.as_mut(), "The battery capacity is getting low.".to_string(),
                                                      &tx, &mut rq, &mut context);
                    }
                }
            },
            Event::PrepareSuspend => {
                tasks.retain(|task| task.id != TaskId::PrepareSuspend);
                wait_for_all(&mut updating, &mut context);
                // Wi-Fi a sync turned on goes off now and does not come back at wake (the wake
                // sync asks again if it needs it).
                let radio_on = context.settings.wifi;
                if std::mem::take(&mut context.wifi_for_sync) {
                    context.settings.wifi = false;
                }
                let path = settings_path();
                save_toml(&context.settings, path.as_path()).map_err(|e| eprintln!("Can't save settings: {:#}.", e)).ok();
                // Stop network work and settle the database before the device sleeps.
                context.inoink.lifecycle(Lifecycle::Suspend);
                context.inoink.quiesce(Duration::from_secs(3));

                if context.settings.frontlight {
                    context.settings.frontlight_levels = context.frontlight.levels();
                    context.frontlight.set_intensity(0.0);
                    context.frontlight.set_warmth(0.0);
                }
                if radio_on {
                    Command::new("scripts/wifi-disable.sh")
                            .status()
                            .ok();
                    context.online = false;
                    context.inoink.lifecycle(Lifecycle::NetworkDown);
                    tx.send(Event::NetworkChanged).ok();
                }
                // https://github.com/koreader/koreader/commit/71afe36
                schedule_task(TaskId::Suspend, Event::Suspend,
                              SUSPEND_WAIT_DELAY, &tx, &mut tasks);
            },
            Event::Suspend => {
                if context.settings.auto_power_off > 0.0 {
                    context.rtc.iter().for_each(|rtc| {
                        rtc.set_alarm(context.settings.auto_power_off)
                           .map_err(|e| eprintln!("Can't set alarm: {:#}.", e))
                           .ok();
                    });
                }
                let before = Local::now();
                println!("{}", before.format("Went to sleep on %B %-d, %Y at %H:%M:%S."));
                Command::new("scripts/suspend.sh")
                        .status()
                        .ok();
                let after = Local::now();
                println!("{}", after.format("Woke up on %B %-d, %Y at %H:%M:%S."));
                Command::new("scripts/resume.sh")
                        .status()
                        .ok();
                inactive_since = Instant::now();
                // If the wake is legitimate, the task will be cancelled by `resume`.
                schedule_task(TaskId::Suspend, Event::Suspend,
                              SUSPEND_WAIT_DELAY, &tx, &mut tasks);
                if context.settings.auto_power_off > 0.0 {
                    let dur = plato_core::chrono::Duration::seconds((86_400.0 * context.settings.auto_power_off) as i64);
                    if let Some(fired) = context.rtc.as_ref()
                                                .and_then(|rtc| rtc.alarm()
                                                                   .map_err(|e| eprintln!("Can't get alarm: {:#}", e))
                                                                   .map(|rwa| !rwa.enabled() ||
                                                                              (rwa.year() <= 1970 &&
                                                                               ((after - before) - dur).num_seconds().abs() < 3))
                                                                   .ok()) {
                        if fired {
                            power_off(view.as_mut(), &mut history, &mut updating, &mut context);
                            exit_status = ExitStatus::PowerOff;
                            break;
                        } else {
                            context.rtc.iter().for_each(|rtc| {
                                rtc.disable_alarm()
                                   .map_err(|e| eprintln!("Can't disable alarm: {:#}.", e))
                                   .ok();
                            });
                        }
                    }
                }
            },
            Event::PrepareShare => {
                if context.shared {
                    continue;
                }

                tasks.clear();
                view.handle_event(&Event::Back, &tx, &mut bus, &mut rq, &mut context);
                while let Some(mut item) = history.pop() {
                    item.view.handle_event(&Event::Back, &tx, &mut bus, &mut rq, &mut context);
                    if item.rotation != context.display.rotation {
                        wait_for_all(&mut updating, &mut context);
                        if let Ok(dims) = context.fb.set_rotation(item.rotation) {
                            raw_sender.send(display_rotate_event(item.rotation)).ok();
                            context.display.rotation = item.rotation;
                            context.display.dims = dims;
                        }
                    }
                    view = item.view;
                }
                let radio_on = context.settings.wifi;
                if std::mem::take(&mut context.wifi_for_sync) {
                    context.settings.wifi = false;
                }
                let path = settings_path();
                save_toml(&context.settings, path.as_path())
                         .map_err(|e| eprintln!("Can't save settings: {:#}.", e)).ok();

                if context.settings.frontlight {
                    context.settings.frontlight_levels = context.frontlight.levels();
                    context.frontlight.set_intensity(0.0);
                    context.frontlight.set_warmth(0.0);
                }
                if radio_on {
                    Command::new("scripts/wifi-disable.sh")
                            .status()
                            .ok();
                    context.online = false;
                    context.inoink.lifecycle(Lifecycle::NetworkDown);
                    tx.send(Event::NetworkChanged).ok();
                }

                let interm = Intermission::new(context.fb.rect(), IntermKind::Share, &mut context);
                rq.add(RenderData::new(interm.id(), *interm.rect(), UpdateMode::Full));
                view.children_mut().push(Box::new(interm) as Box<dyn View>);
                tx.send(Event::Share).ok();
            },
            Event::Share => {
                if context.shared {
                    continue;
                }

                context.shared = true;
                context.inoink.usb_share();
                Command::new("scripts/usb-enable.sh").status().ok();
            },
            Event::Gesture(ge) => {
                if edge_slide.swallows(&ge) {
                    continue;
                }
                match ge {
                    GestureEvent::HoldButtonLong(ButtonCode::Power) => {
                        power_off(view.as_mut(), &mut history, &mut updating, &mut context);
                        exit_status = ExitStatus::PowerOff;
                        break;
                    },
                    GestureEvent::MultiTap(mut points) => {
                        if points[0].x > points[1].x {
                            points.swap(0, 1);
                        }
                        let rect = context.fb.rect();
                        let r1 = Region::from_point(points[0], rect,
                                                    context.settings.reader.strip_width,
                                                    context.settings.reader.corner_width);
                        let r2 = Region::from_point(points[1], rect,
                                                    context.settings.reader.strip_width,
                                                    context.settings.reader.corner_width);
                        match (r1, r2) {
                            (Region::Corner(DiagDir::SouthWest), Region::Corner(DiagDir::NorthEast)) => {
                                rq.add(RenderData::new(view.id(), context.fb.rect(), UpdateMode::Full));
                            },
                            (Region::Corner(DiagDir::NorthWest), Region::Corner(DiagDir::SouthEast)) => {
                                tx.send(Event::Select(EntryId::TakeScreenshot)).ok();
                            },
                            _ => (),
                        }
                    },
                    _ => {
                        handle_event(view.as_mut(), &evt, &tx, &mut bus, &mut rq, &mut context);
                    },
                }
            },
            Event::ToggleFrontlight => {
                context.set_frontlight(!context.settings.frontlight);
                view.handle_event(&Event::ToggleFrontlight, &tx, &mut bus, &mut rq, &mut context);
            },
            Event::OpenArticle(id) => {
                view.children_mut().retain(|child| !child.is::<Menu>());
                match open_article(&mut context, id) {
                    OpenResult::Ready(article) => {
                        let dithered = context.fb.dithered();
                        context.fb.set_dithered(false);
                        if let Some(r) = Reader::new_article(context.fb.rect(), &article, &tx, &mut context) {
                            let mut next_view = Box::new(r) as Box<dyn View>;
                            transfer_notifications(view.as_mut(), next_view.as_mut(), &mut rq, &mut context);
                            history.push(HistoryItem {
                                view,
                                rotation: context.display.rotation,
                                monochrome: context.fb.monochrome(),
                                dithered,
                            });
                            view = next_view;
                        } else {
                            context.fb.set_dithered(dithered);
                            plato_core::view::inoink::actions::release_article(&mut context, article.id, article.version);
                            show_notification(view.as_mut(), "This article could not be opened".to_string(), &tx, &mut rq, &mut context);
                            handle_event(view.as_mut(), &Event::Invalid(Default::default()), &tx, &mut bus, &mut rq, &mut context);
                        }
                    },
                    OpenResult::Fetching => {
                        show_notification(view.as_mut(), "Downloading the article".to_string(), &tx, &mut rq, &mut context);
                    },
                    OpenResult::Unavailable(why) => {
                        show_notification(view.as_mut(), why, &tx, &mut rq, &mut context);
                        handle_event(view.as_mut(), &Event::Invalid(Default::default()), &tx, &mut bus, &mut rq, &mut context);
                    },
                }
            },
            Event::OpenNext(id) => {
                view.children_mut().retain(|child| !child.is::<Menu>());
                if view.is::<Reader>() {
                    match open_article(&mut context, id) {
                        OpenResult::Ready(article) => {
                            // The current article saves its position and releases its lease.
                            handle_event(view.as_mut(), &Event::Back, &tx, &mut bus, &mut rq, &mut context);
                            if let Some(r) = Reader::new_article(context.fb.rect(), &article, &tx, &mut context) {
                                let mut next_view = Box::new(r) as Box<dyn View>;
                                transfer_notifications(view.as_mut(), next_view.as_mut(), &mut rq, &mut context);
                                view = next_view;
                                rq.add(RenderData::new(view.id(), context.fb.rect(), UpdateMode::Full));
                            } else {
                                plato_core::view::inoink::actions::release_article(&mut context, article.id, article.version);
                                show_notification(view.as_mut(), "This article could not be opened".to_string(), &tx, &mut rq, &mut context);
                                tx.send(Event::Back).ok();
                            }
                        },
                        OpenResult::Fetching => {
                            context.inoink.opening = Some((id, plato_core::view::inoink::state::OpenMode::Replace));
                            context.inoink.opening_at = Some(std::time::Instant::now());
                            show_notification(view.as_mut(), "Downloading the next article".to_string(), &tx, &mut rq, &mut context);
                        },
                        OpenResult::Unavailable(why) => {
                            show_notification(view.as_mut(), why, &tx, &mut rq, &mut context);
                        },
                    }
                }
            },
            Event::OpenWebPage(ref url) => {
                view.children_mut().retain(|child| !child.is::<Menu>());
                let rect = context.fb.rect();
                let mut frame = begin_page(&mut context, rect, url, &tx, &mut rq);
                transfer_notifications(view.as_mut(), &mut frame, &mut rq, &mut context);
                history.push(HistoryItem {
                    view,
                    rotation: context.display.rotation,
                    monochrome: context.fb.monochrome(),
                    dithered: context.fb.dithered(),
                });
                view = Box::new(frame);
            },
            Event::WebPage(ref event) => {
                if let Some(reader) = apply_page_event(view.as_mut(), event, &tx, &mut rq, &mut context) {
                    view = Box::new(reader);
                    let views: Vec<_> = history.iter().map(|item| item.view.as_ref()).collect();
                    for index in web_history_prune_indices(&views, view.as_ref()).into_iter().rev() {
                        history.remove(index);
                    }
                }
            },
            Event::ShowDocument(id, kind) => {
                view.children_mut().retain(|child| !child.is::<Menu>());
                if view.is::<Reader>() {
                    match open_document(&mut context, id, kind) {
                        OpenResult::Ready(article) => {
                            // The current document saves its position and releases its lease.
                            handle_event(view.as_mut(), &Event::Back, &tx, &mut bus, &mut rq, &mut context);
                            if let Some(r) = Reader::new_article(context.fb.rect(), &article, &tx, &mut context) {
                                let mut next_view = Box::new(r) as Box<dyn View>;
                                transfer_notifications(view.as_mut(), next_view.as_mut(), &mut rq, &mut context);
                                view = next_view;
                                rq.add(RenderData::new(view.id(), *view.rect(), UpdateMode::Full));
                            } else {
                                show_notification(view.as_mut(), "This document could not be opened".to_string(), &tx, &mut rq, &mut context);
                            }
                        },
                        OpenResult::Fetching => {
                            show_notification(view.as_mut(), "Downloading the comments".to_string(), &tx, &mut rq, &mut context);
                        },
                        OpenResult::Unavailable(why) => {
                            show_notification(view.as_mut(), why, &tx, &mut rq, &mut context);
                        },
                    }
                }
            },
            Event::OpenDetails(id) => {
                view.children_mut().retain(|child| !child.is::<Menu>());
                if let Some(r) = Reader::from_details(context.fb.rect(), id, &tx, &mut context) {
                    let mut next_view = Box::new(r) as Box<dyn View>;
                    transfer_notifications(view.as_mut(), next_view.as_mut(), &mut rq, &mut context);
                    history.push(HistoryItem {
                        view,
                        rotation: context.display.rotation,
                        monochrome: context.fb.monochrome(),
                        dithered: context.fb.dithered(),
                    });
                    view = next_view;
                }
            },
            Event::OpenImage(ref path) => {
                // Only images inside the cache may be enlarged.
                let inside = path.canonicalize().ok().zip(context.inoink.cache.root().canonicalize().ok()).is_some_and(|(p, root)| p.starts_with(root));
                if inside {
                    let iv = ImageView::new(context.fb.rect(), path.clone(), &mut context);
                    let mut next_view = Box::new(iv) as Box<dyn View>;
                    transfer_notifications(view.as_mut(), next_view.as_mut(), &mut rq, &mut context);
                    history.push(HistoryItem {
                        view,
                        rotation: context.display.rotation,
                        monochrome: context.fb.monochrome(),
                        dithered: context.fb.dithered(),
                    });
                    rq.add(RenderData::new(next_view.id(), context.fb.rect(), UpdateMode::Full));
                    view = next_view;
                }
            },
            Event::Sync(ref u) => {
                context.inoink.apply(u);
                if let plato_core::inoink::runtime::Update::Wifi(on) = u {
                    let sleeping = tasks.iter().any(|task| task.id == TaskId::PrepareSuspend || task.id == TaskId::Suspend);
                    if !(*on && sleeping) {
                        wifi_for_sync(*on, &mut context, &tx);
                    }
                }
                if let plato_core::inoink::runtime::Update::Cached(id, _) = u {
                    if let Some((open, mode)) = context.inoink.opening {
                        if open == *id {
                            context.inoink.opening = None;
                            context.inoink.opening_at = None;
                            tx.send(match mode {
                                plato_core::view::inoink::state::OpenMode::Push => Event::OpenArticle(*id),
                                plato_core::view::inoink::state::OpenMode::Replace => Event::OpenNext(*id),
                            }).ok();
                        }
                    }
                }
                if let plato_core::inoink::runtime::Update::Cycle(rep) = u {
                    plato_core::view::inoink::actions::notify_cycle_results(view.as_mut(), rep, &tx, &mut rq, &mut context);
                }
                if let plato_core::inoink::runtime::Update::CacheFailed(id, _) = u {
                    if context.inoink.opening.is_some_and(|(open, _)| open == *id) {
                        context.inoink.opening = None;
                        context.inoink.opening_at = None;
                        show_notification(view.as_mut(), "This article could not be downloaded".to_string(), &tx, &mut rq, &mut context);
                        handle_event(view.as_mut(), &Event::Invalid(Default::default()), &tx, &mut bus, &mut rq, &mut context);
                    }
                }
                if let plato_core::inoink::runtime::Update::CommentsRefreshed(id, r) = u {
                    if context.inoink.opening_comments == Some(*id) {
                        context.inoink.opening_comments = None;
                        if r.is_ok() {
                            tx.send(Event::ShowDocument(*id, plato_core::view::inoink::actions::DocKind::Comments)).ok();
                        }
                    }
                }
                handle_event(view.as_mut(), &evt, &tx, &mut bus, &mut rq, &mut context);
            },
            Event::Open(info) => {
                let rotation = context.display.rotation;
                let dithered = context.fb.dithered();
                if let Some(reader_info) = info.reader.as_ref() {
                    if let Some(n) = reader_info.rotation.map(|n| CURRENT_DEVICE.from_canonical(n)) {
                        if CURRENT_DEVICE.orientation(n) != CURRENT_DEVICE.orientation(rotation) {
                            wait_for_all(&mut updating, &mut context);
                            if let Ok(dims) = context.fb.set_rotation(n) {
                                raw_sender.send(display_rotate_event(n)).ok();
                                context.display.rotation = n;
                                context.display.dims = dims;
                            }
                        }
                    }
                    context.fb.set_dithered(reader_info.dithered);
                } else {
                    context.fb.set_dithered(context.settings.reader.dithered_kinds.contains(&info.file.kind));
                }
                let path = info.file.path.clone();
                if let Some(r) = Reader::new(context.fb.rect(), *info, &tx, &mut context) {
                    let mut next_view = Box::new(r) as Box<dyn View>;
                    transfer_notifications(view.as_mut(), next_view.as_mut(), &mut rq, &mut context);
                    history.push(HistoryItem {
                        view,
                        rotation,
                        monochrome: context.fb.monochrome(),
                        dithered,
                    });
                    view = next_view;
                } else {
                    if context.display.rotation != rotation {
                        if let Ok(dims) = context.fb.set_rotation(rotation) {
                            raw_sender.send(display_rotate_event(rotation)).ok();
                            context.display.rotation = rotation;
                            context.display.dims = dims;
                        }
                    }
                    context.fb.set_dithered(dithered);
                    handle_event(view.as_mut(), &Event::Invalid(path), &tx, &mut bus, &mut rq, &mut context);
                }
            },
            Event::Select(EntryId::About) => {
                let dialog = Dialog::new(ViewId::AboutDialog,
                                         None,
                                         format!("InoInk {}", plato_core::inoink::VERSION),
                                         &mut context);
                rq.add(RenderData::new(dialog.id(), *dialog.rect(), UpdateMode::Gui));
                view.children_mut().push(Box::new(dialog) as Box<dyn View>);
            },
            Event::Select(EntryId::SystemInfo) => {
                view.children_mut().retain(|child| !child.is::<Menu>());
                let html = sys_info_as_html();
                let r = Reader::from_html(context.fb.rect(), &html, None, &tx, &mut context);
                let mut next_view = Box::new(r) as Box<dyn View>;
                transfer_notifications(view.as_mut(), next_view.as_mut(), &mut rq, &mut context);
                history.push(HistoryItem {
                    view,
                    rotation: context.display.rotation,
                    monochrome: context.fb.monochrome(),
                    dithered: context.fb.dithered(),
                });
                view = next_view;
            },
            Event::OpenHtml(ref html, ref link_uri) => {
                view.children_mut().retain(|child| !child.is::<Menu>());
                let r = Reader::from_html(context.fb.rect(), html, link_uri.as_deref(), &tx, &mut context);
                let mut next_view = Box::new(r) as Box<dyn View>;
                transfer_notifications(view.as_mut(), next_view.as_mut(), &mut rq, &mut context);
                history.push(HistoryItem {
                    view,
                    rotation: context.display.rotation,
                    monochrome: context.fb.monochrome(),
                    dithered: context.fb.dithered(),
                });
                view = next_view;
            },
            Event::Select(EntryId::Launch(app_cmd)) => {
                view.children_mut().retain(|child| !child.is::<Menu>());
                let monochrome = context.fb.monochrome();
                let mut next_view: Box<dyn View> = match app_cmd {
                    AppCmd::Calculator => Box::new(Calculator::new(context.fb.rect(), &tx, &mut rq, &mut context)?),
                    AppCmd::Dictionary { ref query, ref language } => Box::new(DictionaryApp::new(context.fb.rect(), query,
                                                                                                  language, &tx, &mut rq, &mut context)),
                    AppCmd::TouchEvents => {
                        Box::new(TouchEvents::new(context.fb.rect(), &mut rq, &mut context))
                    },
                    AppCmd::RotationValues => {
                        Box::new(RotationValues::new(context.fb.rect(), &mut rq, &mut context))
                    },
                };
                transfer_notifications(view.as_mut(), next_view.as_mut(), &mut rq, &mut context);
                history.push(HistoryItem {
                    view,
                    rotation: context.display.rotation,
                    monochrome,
                    dithered: context.fb.dithered(),
                });
                view = next_view;
            },
            Event::OpenFeed(ref feed) if history.iter().any(|item| item.view.is::<InoInkHome>()) => {
                // Unwind to the list in one step: each view left behind saves its place and
                // releases its article, without drawing or sending anything.
                let (quiet, _rx) = mpsc::channel();
                let mut leaving = view;
                let home = loop {
                    if let Some(page) = leaving.downcast_mut::<PageView>() {
                        page.cancel(&context);
                    }
                    leaving.handle_event(&Event::Back, &quiet, &mut VecDeque::new(), &mut RenderQueue::new(), &mut context);
                    let item = history.pop().expect("a list in history");
                    if item.view.is::<InoInkHome>() {
                        break item;
                    }
                    leaving = item.view;
                };
                view = home.view;
                if home.monochrome != context.fb.monochrome() {
                    context.fb.set_monochrome(home.monochrome);
                }
                if home.dithered != context.fb.dithered() {
                    context.fb.set_dithered(home.dithered);
                }
                if *view.rect() != context.fb.rect() {
                    view.resize(context.fb.rect(), &tx, &mut rq, &mut context);
                }
                context.inoink.queue = None;
                let open = Event::Select(EntryId::InoInk(plato_core::view::inoink::actions::InoInkEntry::OpenCategory(plato_core::inoink::model::Collection::Feed(feed.clone()))));
                view.handle_event(&open, &tx, &mut bus, &mut rq, &mut context);
                view.handle_event(&Event::Reseed, &tx, &mut bus, &mut rq, &mut context);
            },
            Event::Back if view.downcast_mut::<PageView>().is_some_and(|page| page.dismiss_qr(&mut rq)) => (),
            Event::Back => {
                if let Some(page) = view.downcast_mut::<PageView>() {
                    page.cancel(&context);
                }
                if let Some(item) = history.pop() {
                    view = item.view;
                    if item.monochrome != context.fb.monochrome() {
                        context.fb.set_monochrome(item.monochrome);
                    }
                    if item.dithered != context.fb.dithered() {
                        context.fb.set_dithered(item.dithered);
                    }
                    // A fixed orientation stays; otherwise the view comes back as it was.
                    let fixed = matches!(context.settings.rotation_lock, Some(RotationLock::Portrait | RotationLock::Landscape));
                    if !fixed && CURRENT_DEVICE.orientation(item.rotation) != CURRENT_DEVICE.orientation(context.display.rotation) {
                        wait_for_all(&mut updating, &mut context);
                        if let Ok(dims) = context.fb.set_rotation(item.rotation) {
                            raw_sender.send(display_rotate_event(item.rotation)).ok();
                            context.display.rotation = item.rotation;
                            context.display.dims = dims;
                        }
                    }
                    if *view.rect() != context.fb.rect() {
                        view.resize(context.fb.rect(), &tx, &mut rq, &mut context);
                    }
                    view.handle_event(&Event::Reseed, &tx, &mut bus, &mut rq, &mut context);
                } else if !view.is::<InoInkHome>() {
                    break;
                }
            },
            Event::TogglePresetMenu(rect, index) => {
                if let Some(index) = locate_by_id(view.as_ref(), ViewId::PresetMenu) {
                    let rect = *view.child(index).rect();
                    view.children_mut().remove(index);
                    rq.add(RenderData::expose(rect, UpdateMode::Gui));
                } else {
                    let preset_menu = Menu::new(rect, ViewId::PresetMenu, MenuKind::Contextual,
                                                vec![EntryKind::Command("Remove".to_string(),
                                                                        EntryId::RemovePreset(index))],
                                                &mut context);
                    rq.add(RenderData::new(preset_menu.id(), *preset_menu.rect(), UpdateMode::Gui));
                    view.children_mut().push(Box::new(preset_menu) as Box<dyn View>);
                }
            },
            Event::Show(ViewId::Frontlight) => {
                if !CURRENT_DEVICE.has_frontlight() {
                    continue;
                }
                if !context.settings.frontlight {
                    context.set_frontlight(true);
                    view.handle_event(&Event::ToggleFrontlight, &tx, &mut bus, &mut rq, &mut context);
                }
                let flw = LightPanel::new(context.fb.rect(), &context);
                rq.add(RenderData::new(flw.id(), *flw.rect(), UpdateMode::Gui));
                view.children_mut().push(Box::new(flw) as Box<dyn View>);
            },
            Event::ToggleInputHistoryMenu(id, rect) => {
                toggle_input_history_menu(view.as_mut(), id, rect, None, &mut rq, &mut context);
            },
            Event::ToggleNear(ViewId::KeyboardLayoutMenu, rect) => {
                toggle_keyboard_layout_menu(view.as_mut(), rect, None, &mut rq, &mut context);
            },
            Event::Close(ViewId::Frontlight) => {
                if let Some(index) = locate_by_id(view.as_ref(), ViewId::Frontlight) {
                    let rect = *view.child(index).rect();
                    view.children_mut().remove(index);
                    rq.add(RenderData::expose(rect, UpdateMode::Gui));
                }
            },
            Event::Close(id) => {
                if let Some(index) = locate_by_id(view.as_ref(), id) {
                    let rect = overlapping_rectangle(view.child(index));
                    rq.add(RenderData::expose(rect, UpdateMode::Gui));
                    view.children_mut().remove(index);
                }
            },
            Event::Select(EntryId::ToggleInverted) => {
                context.fb.toggle_inverted();
                context.settings.inverted = context.fb.inverted();
                rq.add(RenderData::new(view.id(), context.fb.rect(), UpdateMode::Full));
            },
            Event::Select(EntryId::ToggleDithered) => {
                context.fb.toggle_dithered();
                rq.add(RenderData::new(view.id(), context.fb.rect(), UpdateMode::Full));
            },
            Event::Select(EntryId::Rotate(n)) if n != context.display.rotation && view.might_rotate() => {
                wait_for_all(&mut updating, &mut context);
                if let Ok(dims) = context.fb.set_rotation(n) {
                    raw_sender.send(display_rotate_event(n)).ok();
                    context.display.rotation = n;
                    let fb_rect = Rectangle::from(dims);
                    if context.display.dims != dims {
                        context.display.dims = dims;
                        view.resize(fb_rect, &tx, &mut rq, &mut context);
                    } else {
                        rq.add(RenderData::new(view.id(), context.fb.rect(), UpdateMode::Full));
                    }
                }
            },
            Event::Select(EntryId::SetRotationLock(rotation_lock)) => {
                // A fixed orientation turns the screen now; it is kept only if that worked.
                let n = manage::locked_rotation(context.display.rotation, rotation_lock);
                if n == context.display.rotation {
                    context.settings.rotation_lock = rotation_lock;
                } else if !view.might_rotate() {
                    show_notification(view.as_mut(), "Could not rotate screen".to_string(), &tx, &mut rq, &mut context);
                } else {
                    wait_for_all(&mut updating, &mut context);
                    match context.fb.set_rotation(n) {
                        Ok(dims) => {
                            raw_sender.send(display_rotate_event(n)).ok();
                            context.display.rotation = n;
                            context.settings.rotation_lock = rotation_lock;
                            if context.display.dims != dims {
                                context.display.dims = dims;
                                view.resize(Rectangle::from(dims), &tx, &mut rq, &mut context);
                            } else {
                                rq.add(RenderData::new(view.id(), context.fb.rect(), UpdateMode::Full));
                            }
                        },
                        Err(e) => {
                            eprintln!("Can't rotate: {:#}.", e);
                            show_notification(view.as_mut(), "Could not rotate screen".to_string(), &tx, &mut rq, &mut context);
                        },
                    }
                }
            },
            Event::Select(EntryId::SetButtonScheme(button_scheme)) => {
                context.settings.button_scheme = button_scheme;

                // Sending a pseudo event into the raw_events channel toggles the inversion in the device_events channel
                match button_scheme {
                    ButtonScheme::Natural => {
                        raw_sender.send(button_scheme_event(VAL_RELEASE)).ok();
                    },
                    ButtonScheme::Inverted => {
                        raw_sender.send(button_scheme_event(VAL_PRESS)).ok();
                    }
                }
            },
            Event::SetWifi(enable) => {
                set_wifi(enable, &mut context, &tx);
            },
            Event::Select(EntryId::ToggleWifi) => {
                set_wifi(!context.settings.wifi, &mut context, &tx);
            },
            Event::Select(EntryId::TakeScreenshot) => {
                let name = Local::now().format("screenshot-%Y%m%d_%H%M%S.png");
                let msg = match context.fb.save(&name.to_string()) {
                    Err(e) => format!("{}", e),
                    Ok(_) => format!("Saved {}.", name),
                };
                show_notification(view.as_mut(), msg, &tx, &mut rq, &mut context);
            },
            Event::Notify(msg) => {
                show_notification(view.as_mut(), msg, &tx, &mut rq, &mut context);
            },
            Event::Select(EntryId::Reboot) => {
                exit_status = ExitStatus::Reboot;
                break;
            },
            Event::Select(EntryId::Quit) => {
                show_quit_screen(view.as_mut(), &mut history, &mut updating, &mut context);
                break;
            },
            Event::MightSuspend if context.settings.auto_suspend > 0.0 => {
                if context.shared || tasks.iter().any(|task| task.id == TaskId::PrepareSuspend ||
                                                             task.id == TaskId::Suspend) {
                    inactive_since = Instant::now();
                    continue;
                }
                let seconds = 60.0 * context.settings.auto_suspend;
                if inactive_since.elapsed() > Duration::from_secs_f32(seconds) {
                    view.handle_event(&Event::Suspend, &tx, &mut bus, &mut rq, &mut context);
                    let interm = Intermission::for_view(context.fb.rect(), IntermKind::Suspend, view.as_ref(), &mut context);
                    rq.add(RenderData::new(interm.id(), *interm.rect(), UpdateMode::Full));
                    schedule_task(TaskId::PrepareSuspend, Event::PrepareSuspend,
                                  PREPARE_SUSPEND_WAIT_DELAY, &tx, &mut tasks);
                    view.children_mut().push(Box::new(interm) as Box<dyn View>);
                }
            },
            _ => {
                handle_event(view.as_mut(), &evt, &tx, &mut bus, &mut rq, &mut context);
            },
        }

        // A navigation pushed over a PageView abandons that attempt too.
        if let Some(previous) = previous_page {
            if let Some(page) = history.last_mut().and_then(|item| item.view.downcast_mut::<PageView>()).filter(|page| page.id() == previous) {
                page.cancel(&context);
            }
        }

        let had_work = !rq.is_empty();
        process_render_queue(view.as_ref(), &mut rq, &mut context, &mut updating);
        if first_frame && had_work {
            first_frame = false;
            log_startup("first list frame sent", started);
        }

        while let Some(ce) = bus.pop_front() {
            tx.send(ce).ok();
        }
    }

    if exit_status == ExitStatus::Quit && !CURRENT_DEVICE.has_gyroscope() && context.display.rotation != initial_rotation {
        context.fb.set_rotation(initial_rotation).ok();
    }

    if tasks.iter().all(|task| task.id != TaskId::Suspend) {
        if context.settings.frontlight {
            context.settings.frontlight_levels = context.frontlight.levels();
        }
    }

    if let Some(h) = context.inoink.handle.take() {
        h.shutdown();
    }
    // Wi-Fi a sync turned on goes off with InoInk.
    if std::mem::take(&mut context.wifi_for_sync) {
        context.settings.wifi = false;
        Command::new("scripts/wifi-disable.sh").status().ok();
    }
    if let Some(store) = context.inoink.store() {
        store.checkpoint().ok();
    }

    let path = settings_path();
    save_toml(&context.settings, path.as_path()).context("can't save settings")?;

    match exit_status {
        ExitStatus::Reboot => {
            File::create("/tmp/reboot").ok();
        },
        ExitStatus::PowerOff => {
            File::create("/tmp/power_off").ok();
        },
        _ => (),
    }

    Ok(())
}
