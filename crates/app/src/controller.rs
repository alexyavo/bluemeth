//! The menu bar UI: one status item, one menu, one controller object.
//!
//! Memory discipline: every AppKit object is held through `Retained<_>` and
//! released by Rust's drop rules. The controller is the target of the menu
//! items (AppKit holds targets weakly) and of the repeating timer (which
//! retains its target), so the timer is always invalidated before it is
//! dropped, breaking the only cycle this design could form.

use std::cell::RefCell;
use std::time::Duration;

use bluemeth_core::{AssertionKind, Inhibitor, Monotonic, format_duration, now, parse_duration};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSApplicationActivationPolicy,
    NSApplicationDelegate, NSCellImagePosition, NSControlStateValue, NSControlStateValueMixed,
    NSControlStateValueOff, NSControlStateValueOn, NSFont, NSFontWeightRegular, NSImage, NSMenu,
    NSMenuDelegate, NSMenuItem, NSStatusBar, NSStatusItem, NSTextField, NSVariableStatusItemLength,
    NSWorkspace,
};
use objc2_foundation::{
    NSData, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSRunLoop,
    NSRunLoopCommonModes, NSSize, NSString, NSTimer, NSURL, ns_string,
};

use crate::format::countdown;
use crate::input_activity;
use crate::login_item::{self, LoginItem};
use crate::prefs;
use crate::presets::{PRESETS, is_preset};
use crate::settings::{MENU_KINDS, Settings};
use crate::simulation::{CHECK_INTERVAL, Simulation};

const APP_NAME: &str = "bluemeth";
/// Menu bar icons rendered by scripts/make-icon.sh: the pill in colour while
/// keeping awake, grey and faded while idle. Each TIFF holds 1x and 2x images.
const ICON_ACTIVE: &[u8] = include_bytes!("../../../assets/StatusIcon.tiff");
const ICON_IDLE: &[u8] = include_bytes!("../../../assets/StatusIconIdle.tiff");
/// Tag of the "Custom…" timeout item; presets use their seconds as tag.
const CUSTOM_TAG: isize = -1;

struct State {
    settings: Settings,
    inhibitor: Inhibitor,
    simulation: Simulation,
    session_deadline: Option<Monotonic>,
    last_error: Option<String>,
}

impl State {
    fn new(settings: Settings) -> Self {
        Self {
            settings,
            inhibitor: Inhibitor::new(APP_NAME),
            simulation: Simulation::default(),
            session_deadline: None,
            last_error: None,
        }
    }

    fn is_active(&self) -> bool {
        self.inhibitor.is_active() || self.simulation.is_active()
    }

    fn deadline(&self) -> Option<Monotonic> {
        self.session_deadline
    }

    /// Permission is checked by the controller before enabling simulation.
    fn reconcile(&mut self, restart: bool) {
        let time = now();
        let previous_deadline = if restart {
            None
        } else {
            self.deadline().filter(|deadline| *deadline > time)
        };
        let config = self.settings.to_config();
        let result = if restart && config.any_enabled() {
            self.inhibitor.restart(&config)
        } else {
            self.inhibitor.apply(&config)
        };
        self.last_error = result.err().map(|e| e.to_string());
        let deadline = previous_deadline
            .or_else(|| self.inhibitor.deadline())
            .or_else(|| self.settings.timeout().map(|timeout| time + timeout));
        self.simulation
            .configure(self.settings.simulate_activity, deadline, time);
        // Preserve the common deadline when either simulation or the last
        // power assertion is disabled while the other remains active.
        self.session_deadline = self.is_active().then_some(deadline).flatten();
    }

    fn expire_if_due(&mut self, time: Monotonic) -> bool {
        if self.deadline().is_none_or(|deadline| time < deadline) {
            return false;
        }
        self.settings.set_all(false);
        self.simulation.configure(false, None, time);
        self.session_deadline = None;
        self.last_error = self.inhibitor.release_all().err().map(|e| e.to_string());
        true
    }
}

struct Ui {
    status_item: Retained<NSStatusItem>,
    image_active: Option<Retained<NSImage>>,
    image_idle: Option<Retained<NSImage>>,
    menu: Retained<NSMenu>,
    toggle_all_item: Retained<NSMenuItem>,
    error_item: Retained<NSMenuItem>,
    kind_items: Vec<(AssertionKind, Retained<NSMenuItem>)>,
    user_active_item: Retained<NSMenuItem>,
    simulate_activity_item: Retained<NSMenuItem>,
    timeout_items: Vec<Retained<NSMenuItem>>,
    custom_item: Retained<NSMenuItem>,
    login_item: Retained<NSMenuItem>,
    quit_item: Retained<NSMenuItem>,
}

struct Ivars {
    state: RefCell<State>,
    ui: Ui,
    timer: RefCell<Option<Retained<NSTimer>>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and `Controller` does
    // not implement `Drop` (its ivars drop on dealloc).
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BluemethController"]
    #[ivars = Ivars]
    struct Controller;

    unsafe impl NSObjectProtocol for Controller {}

    unsafe impl NSApplicationDelegate for Controller {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn application_did_finish_launching(&self, _notification: &NSNotification) {
            self.apply_settings();
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn application_will_terminate(&self, _notification: &NSNotification) {
            self.stop_timer();
            let mut state = self.ivars().state.borrow_mut();
            if let Err(err) = state.inhibitor.release_all() {
                eprintln!("{APP_NAME}: {err}");
            }
        }
    }

    unsafe impl NSMenuDelegate for Controller {
        #[unsafe(method(menuWillOpen:))]
        fn menu_will_open(&self, _menu: &NSMenu) {
            self.sync_ui();
        }
    }

    impl Controller {
        #[unsafe(method(toggleKind:))]
        fn toggle_kind(&self, sender: &NSMenuItem) {
            let index = usize::try_from(sender.tag()).unwrap_or(usize::MAX);
            let Some(kind) = MENU_KINDS.get(index).copied() else {
                return;
            };
            {
                let mut state = self.ivars().state.borrow_mut();
                // Flip relative to what is *really* held, so a failed
                // assertion shown as "off" turns on when clicked.
                let on_now = state.inhibitor.current().is_enabled(kind);
                state.settings.set_kind(kind, !on_now);
            }
            self.apply_settings();
        }

        #[unsafe(method(toggleUserActive:))]
        fn toggle_user_active(&self, _sender: &NSMenuItem) {
            {
                let mut state = self.ivars().state.borrow_mut();
                let on_now = state.inhibitor.current().declare_user_active;
                state.settings.user_active = !on_now;
            }
            self.apply_settings();
        }

        #[unsafe(method(toggleSimulateActivity:))]
        fn toggle_simulate_activity(&self, _sender: &NSMenuItem) {
            let enable = !self.ivars().state.borrow().simulation.is_active();
            if enable && !input_activity::request_access() {
                self.show_activity_permission();
                return;
            }
            self.ivars().state.borrow_mut().settings.simulate_activity = enable;
            self.apply_settings();
        }

        #[unsafe(method(selectTimeout:))]
        fn select_timeout(&self, sender: &NSMenuItem) {
            let tag = sender.tag();
            let secs = if tag == CUSTOM_TAG {
                match self.prompt_custom_timeout() {
                    Some(secs) => secs,
                    None => return,
                }
            } else {
                u64::try_from(tag).unwrap_or(0)
            };
            self.ivars().state.borrow_mut().settings.timeout_secs = secs;
            self.restart_with_settings();
        }

        #[unsafe(method(toggleAll:))]
        fn toggle_all(&self, _sender: &NSMenuItem) {
            {
                let mut state = self.ivars().state.borrow_mut();
                let enable = !state.is_active();
                state.settings.set_all(enable);
            }
            self.apply_settings();
        }

        #[unsafe(method(toggleLaunchAtLogin:))]
        fn toggle_launch_at_login(&self, _sender: &NSMenuItem) {
            let enable = !matches!(login_item::status(), LoginItem::Enabled);
            if let Err(err) = login_item::set_enabled(enable) {
                self.show_error("Could not update Launch at Login", &err);
            }
            self.sync_ui();
        }

        #[unsafe(method(quit:))]
        fn quit(&self, _sender: &NSMenuItem) {
            NSApplication::sharedApplication(self.mtm()).terminate(None);
        }

        #[unsafe(method(tick:))]
        fn tick(&self, _timer: &NSTimer) {
            self.on_tick();
        }

        /// Open the menu as if the status item had been clicked.
        #[unsafe(method(openMenu:))]
        fn open_menu(&self, _sender: Option<&AnyObject>) {
            if let Some(button) = self.ivars().ui.status_item.button(self.mtm()) {
                // SAFETY: simulating a click on our own status bar button from
                // the main thread, exactly as a user click would arrive.
                unsafe { button.performClick(None) };
            }
        }
    }
);

impl Controller {
    fn new(mtm: MainThreadMarker, ui: Ui, state: State) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars {
            state: RefCell::new(state),
            ui,
            timer: RefCell::new(None),
        });
        // SAFETY: `init` on an NSObject subclass whose ivars are already set.
        unsafe { msg_send![super(this), init] }
    }

    /// Point every actionable menu item at this controller.
    fn install_targets(&self) {
        let ui = &self.ivars().ui;
        let target: &AnyObject = self;
        let items = ui
            .kind_items
            .iter()
            .map(|(_, item)| item)
            .chain(ui.timeout_items.iter())
            .chain([
                &ui.user_active_item,
                &ui.simulate_activity_item,
                &ui.custom_item,
                &ui.toggle_all_item,
                &ui.login_item,
                &ui.quit_item,
            ]);
        for item in items {
            // SAFETY: NSMenuItem holds its target weakly; the controller is
            // kept alive by `run()` for the whole life of the process, so it
            // always outlives the menu.
            unsafe { item.setTarget(Some(target)) };
        }
        ui.menu.setDelegate(Some(ProtocolObject::from_ref(self)));
    }

    /// Persist settings and reconcile the inhibitor with them.
    fn apply_settings(&self) {
        self.reconcile_settings(false);
    }

    /// Like `apply_settings`, but restart the countdown from the full timeout.
    fn restart_with_settings(&self) {
        self.reconcile_settings(true);
    }

    fn reconcile_settings(&self, restart: bool) {
        {
            let mut state = self.ivars().state.borrow_mut();
            // Restoring settings never opens a permission prompt. Missing or
            // revoked access turns this option off, with an actionable error.
            let access_missing = state.settings.simulate_activity && !input_activity::has_access();
            if access_missing {
                state.settings.simulate_activity = false;
            }
            state.reconcile(restart);
            if access_missing {
                state.last_error = Some(input_activity::ACCESS_ERROR.to_owned());
            }
            prefs::save(&state.settings);
        }
        self.after_state_change();
    }

    fn after_state_change(&self) {
        if let Some(err) = &self.ivars().state.borrow().last_error {
            eprintln!("{APP_NAME}: {err}");
        }
        self.sync_ui();
        self.reschedule_timer();
    }

    fn on_tick(&self) {
        let expired = {
            let mut state = self.ivars().state.borrow_mut();
            if state.expire_if_due(now()) {
                prefs::save(&state.settings);
                true
            } else {
                false
            }
        };
        if expired {
            self.after_state_change();
            return;
        }
        let changed = {
            let mut state = self.ivars().state.borrow_mut();
            let mut changed = false;
            if let Err(err) = state.inhibitor.refresh_user_activity() {
                state.last_error = Some(err.to_string());
                changed = true;
            }
            if state.simulation.check_due(now()) {
                if let Err(err) = input_activity::pulse_if_idle() {
                    state.settings.simulate_activity = false;
                    state.simulation.configure(false, None, now());
                    if !state.is_active() {
                        state.session_deadline = None;
                    }
                    state.last_error = Some(err.to_owned());
                    prefs::save(&state.settings);
                    changed = true;
                }
            }
            changed
        };
        if changed {
            self.after_state_change();
        } else {
            self.update_status_button();
        }
    }

    /// Run a timer only when there is something to do: 1 Hz while a
    /// countdown is showing, otherwise at the activity check interval.
    fn reschedule_timer(&self) {
        self.stop_timer();
        let interval = {
            let state = self.ivars().state.borrow();
            if !state.is_active() {
                return;
            }
            if state.deadline().is_some() {
                1.0
            } else if state.inhibitor.next_user_activity_due().is_some() {
                Inhibitor::USER_ACTIVITY_INTERVAL.as_secs_f64() / 2.0
            } else if state.simulation.is_active() {
                CHECK_INTERVAL.as_secs_f64()
            } else {
                return;
            }
        };
        let target: &AnyObject = self;
        // SAFETY: `tick:` is defined above with the matching signature. The
        // timer retains `self`; it is stored in our ivars and invalidated in
        // `stop_timer` before being replaced or on termination.
        let timer = unsafe {
            NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(
                interval,
                target,
                sel!(tick:),
                None,
                true,
            )
        };
        // Let the kernel coalesce wake-ups with other timers.
        timer.setTolerance(interval * 0.1);
        // SAFETY: `NSRunLoopCommonModes` is a constant exported by Foundation.
        let modes = unsafe { NSRunLoopCommonModes };
        // SAFETY: scheduling on the main run loop from the main thread; common
        // modes keep the countdown ticking while the menu is open.
        unsafe { NSRunLoop::currentRunLoop().addTimer_forMode(&timer, modes) };
        *self.ivars().timer.borrow_mut() = Some(timer);
    }

    fn stop_timer(&self) {
        if let Some(timer) = self.ivars().timer.borrow_mut().take() {
            timer.invalidate();
        }
    }

    /// Make every menu item reflect what is actually held.
    fn sync_ui(&self) {
        let ui = &self.ivars().ui;
        let (current, settings, active, error) = {
            let state = self.ivars().state.borrow();
            (
                state.inhibitor.current(),
                state.settings,
                state.is_active(),
                state.last_error.clone(),
            )
        };

        for (kind, item) in &ui.kind_items {
            item.setState(state_value(current.is_enabled(*kind)));
        }
        ui.user_active_item
            .setState(state_value(current.declare_user_active));
        ui.simulate_activity_item
            .setState(state_value(settings.simulate_activity));

        for item in &ui.timeout_items {
            let secs = u64::try_from(item.tag()).unwrap_or(u64::MAX);
            item.setState(state_value(secs == settings.timeout_secs));
        }
        if is_preset(settings.timeout_secs) {
            ui.custom_item.setTitle(ns_string!("Custom…"));
            ui.custom_item.setState(NSControlStateValueOff);
        } else {
            let label = format!(
                "Custom ({})…",
                format_duration(Duration::from_secs(settings.timeout_secs))
            );
            ui.custom_item.setTitle(&NSString::from_str(&label));
            ui.custom_item.setState(NSControlStateValueOn);
        }

        ui.toggle_all_item.setTitle(if active {
            ns_string!("Disable")
        } else {
            ns_string!("Enable")
        });

        match login_item::status() {
            LoginItem::Enabled => {
                ui.login_item.setEnabled(true);
                ui.login_item.setState(NSControlStateValueOn);
                ui.login_item.setToolTip(None);
            }
            LoginItem::Disabled => {
                ui.login_item.setEnabled(true);
                ui.login_item.setState(NSControlStateValueOff);
                ui.login_item.setToolTip(None);
            }
            LoginItem::RequiresApproval => {
                ui.login_item.setEnabled(true);
                ui.login_item.setState(NSControlStateValueMixed);
                ui.login_item.setToolTip(Some(ns_string!(
                    "Approve bluemeth in System Settings › General › Login Items"
                )));
            }
            LoginItem::Unavailable(why) => {
                ui.login_item.setEnabled(false);
                ui.login_item.setState(NSControlStateValueOff);
                ui.login_item.setToolTip(Some(&NSString::from_str(why)));
            }
        }

        match error {
            Some(err) => {
                ui.error_item
                    .setTitle(&NSString::from_str(&format!("⚠︎ {err}")));
                ui.error_item.setHidden(false);
            }
            None => ui.error_item.setHidden(true),
        }

        self.update_status_button();
    }

    fn update_status_button(&self) {
        let ui = &self.ivars().ui;
        let Some(button) = ui.status_item.button(self.mtm()) else {
            return;
        };
        let (active, remaining, held) = {
            let state = self.ivars().state.borrow();
            let current = state.inhibitor.current();
            let held: Vec<&str> = MENU_KINDS
                .iter()
                .filter(|k| current.is_enabled(**k))
                .map(|k| k.label().trim_start_matches("Prevent "))
                .chain(current.declare_user_active.then_some("User Active"))
                .chain(state.simulation.is_active().then_some("Simulate Activity"))
                .collect();
            (
                state.is_active(),
                state
                    .deadline()
                    .map(|deadline| deadline.remaining_from(now())),
                held.join(", "),
            )
        };

        let image = if active {
            &ui.image_active
        } else {
            &ui.image_idle
        };
        button.setImage(image.as_deref());

        if let Some(left) = remaining.filter(|_| active) {
            button.setTitle(&NSString::from_str(&countdown(left)));
            button.setImagePosition(NSCellImagePosition::ImageLeft);
        } else {
            button.setTitle(ns_string!(""));
            button.setImagePosition(NSCellImagePosition::ImageOnly);
        }

        let tooltip = if active {
            format!("{APP_NAME}: active ({held})")
        } else {
            format!("{APP_NAME}: sleep allowed")
        };
        button.setToolTip(Some(&NSString::from_str(&tooltip)));
    }

    /// Ask for a duration. Returns seconds, or `None` if cancelled.
    fn prompt_custom_timeout(&self) -> Option<u64> {
        let mtm = self.mtm();
        NSApplication::sharedApplication(mtm).activate();

        let alert = NSAlert::new(mtm);
        alert.setMessageText(ns_string!("Custom timeout"));
        alert.setInformativeText(ns_string!(
            "Seconds, or a duration such as 90s, 45m or 1h30m."
        ));
        alert.addButtonWithTitle(ns_string!("Set"));
        alert.addButtonWithTitle(ns_string!("Cancel"));

        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(220.0, 24.0));
        let field = NSTextField::initWithFrame(NSTextField::alloc(mtm), frame);
        field.setPlaceholderString(Some(ns_string!("1h30m")));
        let current = self.ivars().state.borrow().settings.timeout_secs;
        if current > 0 && !is_preset(current) {
            let text = format_duration(Duration::from_secs(current)).replace(' ', "");
            field.setStringValue(&NSString::from_str(&text));
        }
        alert.setAccessoryView(Some(&field));
        alert.window().setInitialFirstResponder(Some(&field));

        loop {
            if alert.runModal() != NSAlertFirstButtonReturn {
                return None;
            }
            let text = field.stringValue().to_string();
            match parse_duration(&text) {
                Ok(duration) if duration > Duration::ZERO => {
                    return Some(duration.as_secs().max(1));
                }
                Ok(_) => {
                    alert.setInformativeText(ns_string!("The timeout must be longer than zero."));
                }
                Err(err) => alert.setInformativeText(&NSString::from_str(&err.to_string())),
            }
        }
    }

    fn show_activity_permission(&self) {
        let mtm = self.mtm();
        NSApplication::sharedApplication(mtm).activate();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(ns_string!("Allow activity simulation"));
        alert.setInformativeText(&NSString::from_str(&input_activity::access_instructions()));
        alert.addButtonWithTitle(ns_string!("Open Settings"));
        alert.addButtonWithTitle(ns_string!("Not Now"));
        if alert.runModal() != NSAlertFirstButtonReturn {
            return;
        }

        // macOS 27 calls this pane Device Control and Data Access, but still
        // routes the legacy Accessibility link to it. Earlier versions use
        // the same link for the pane named Accessibility.
        let url = NSURL::URLWithString(ns_string!(
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        ));
        if !url.is_some_and(|url| NSWorkspace::sharedWorkspace().openURL(&url)) {
            self.show_error(
                "Could not open System Settings",
                &format!(
                    "Open System Settings › Privacy & Security › {} and enable bluemeth.",
                    input_activity::permission_pane_name()
                ),
            );
        }
    }

    fn show_error(&self, title: &str, detail: &str) {
        let mtm = self.mtm();
        NSApplication::sharedApplication(mtm).activate();
        let alert = NSAlert::new(mtm);
        alert.setAlertStyle(NSAlertStyle::Warning);
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(detail));
        alert.addButtonWithTitle(ns_string!("OK"));
        alert.runModal();
    }
}

fn state_value(on: bool) -> NSControlStateValue {
    if on {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    }
}

fn menu_item(mtm: MainThreadMarker, title: &str, action: Option<Sel>) -> Retained<NSMenuItem> {
    menu_item_with_key(mtm, title, action, "")
}

fn menu_item_with_key(
    mtm: MainThreadMarker,
    title: &str,
    action: Option<Sel>,
    key: &str,
) -> Retained<NSMenuItem> {
    // SAFETY: the designated NSMenuItem initialiser. The action, when given,
    // names a method defined on `Controller`, which `install_targets` makes
    // the target before the menu can be shown.
    unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            action,
            &NSString::from_str(key),
        )
    }
}

fn status_image(tiff: &[u8]) -> Option<Retained<NSImage>> {
    let image = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(tiff))?;
    image.setAccessibilityDescription(Some(&NSString::from_str(APP_NAME)));
    Some(image)
}

fn build_ui(mtm: MainThreadMarker) -> Ui {
    let status_item =
        NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    let image_active = status_image(ICON_ACTIVE);
    let image_idle = status_image(ICON_IDLE);
    if let Some(button) = status_item.button(mtm) {
        button.setImage(image_idle.as_deref());
        button.setImagePosition(NSCellImagePosition::ImageOnly);
        // Monospaced digits stop the countdown from jittering sideways.
        let size = NSFont::menuBarFontOfSize(0.0).pointSize();
        // SAFETY: `NSFontWeightRegular` is a constant exported by AppKit.
        let weight = unsafe { NSFontWeightRegular };
        button.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(
            size, weight,
        )));
    }

    let menu = NSMenu::new(mtm);
    menu.setAutoenablesItems(false);

    let toggle_all_item = menu_item(mtm, "Enable", Some(sel!(toggleAll:)));
    menu.addItem(&toggle_all_item);
    let error_item = menu_item(mtm, "", None);
    error_item.setEnabled(false);
    error_item.setHidden(true);
    menu.addItem(&error_item);
    menu.addItem(&NSMenuItem::separatorItem(mtm));

    let mut kind_items = Vec::with_capacity(MENU_KINDS.len());
    for (index, kind) in MENU_KINDS.iter().enumerate() {
        let item = menu_item(mtm, kind.label(), Some(sel!(toggleKind:)));
        item.setTag(index as isize);
        item.setToolTip(Some(&NSString::from_str(kind.description())));
        menu.addItem(&item);
        kind_items.push((*kind, item));
    }
    let user_active_item = menu_item(mtm, "Declare User Active", Some(sel!(toggleUserActive:)));
    user_active_item.setToolTip(Some(ns_string!(
        "Wakes the display and postpones display sleep every 30 s; does not simulate keyboard or mouse input"
    )));
    menu.addItem(&user_active_item);
    let simulate_activity_item = menu_item(
        mtm,
        "Simulate Activity",
        Some(sel!(toggleSimulateActivity:)),
    );
    simulate_activity_item.setToolTip(Some(&NSString::from_str(&format!(
        "Simulates mouse movement without changing the pointer position after 60 s idle to help apps such as Slack stay active. Requires {} permission; may reveal hover controls or keep the display awake.",
        input_activity::permission_pane_name()
    ))));
    menu.addItem(&simulate_activity_item);
    menu.addItem(&NSMenuItem::separatorItem(mtm));

    let timeout_item = menu_item(mtm, "Timeout", None);
    let timeout_menu = NSMenu::new(mtm);
    timeout_menu.setAutoenablesItems(false);
    let mut timeout_items = Vec::with_capacity(PRESETS.len());
    for preset in PRESETS {
        let item = menu_item(mtm, preset.label, Some(sel!(selectTimeout:)));
        item.setTag(isize::try_from(preset.secs).unwrap_or(isize::MAX));
        timeout_menu.addItem(&item);
        timeout_items.push(item);
    }
    timeout_menu.addItem(&NSMenuItem::separatorItem(mtm));
    let custom_item = menu_item(mtm, "Custom…", Some(sel!(selectTimeout:)));
    custom_item.setTag(CUSTOM_TAG);
    timeout_menu.addItem(&custom_item);
    timeout_item.setSubmenu(Some(&timeout_menu));
    menu.addItem(&timeout_item);
    menu.addItem(&NSMenuItem::separatorItem(mtm));

    let login_item = menu_item(mtm, "Launch at Login", Some(sel!(toggleLaunchAtLogin:)));
    menu.addItem(&login_item);
    menu.addItem(&NSMenuItem::separatorItem(mtm));

    let quit_item = menu_item_with_key(mtm, &format!("Quit {APP_NAME}"), Some(sel!(quit:)), "q");
    menu.addItem(&quit_item);

    status_item.setMenu(Some(&menu));

    Ui {
        status_item,
        image_active,
        image_idle,
        menu,
        toggle_all_item,
        error_item,
        kind_items,
        user_active_item,
        simulate_activity_item,
        timeout_items,
        custom_item,
        login_item,
        quit_item,
    }
}

/// Build the UI and run the AppKit main loop. Never returns.
pub fn run() {
    let mtm = MainThreadMarker::new().expect("bluemeth must start on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    // No Dock icon, no menu bar of our own: a pure status item app.
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let state = State::new(prefs::load());
    let ui = build_ui(mtm);
    let controller = Controller::new(mtm, ui, state);
    controller.install_targets();
    app.setDelegate(Some(ProtocolObject::from_ref(&*controller)));

    #[cfg(debug_assertions)]
    debug_hooks(&controller);

    app.run();
}

/// Debug builds only: `BLUEMETH_DEBUG_OPEN_MENU=1` opens the menu shortly
/// after launch so the UI can be screenshotted from a script.
#[cfg(debug_assertions)]
fn debug_hooks(controller: &Controller) {
    if std::env::var_os("BLUEMETH_DEBUG_OPEN_MENU").is_none() {
        return;
    }
    let target: &AnyObject = controller;
    // SAFETY: `openMenu:` is defined on `Controller`; a one-shot timer retains
    // its target until it fires, and the controller outlives it anyway.
    let timer = unsafe {
        NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(
            0.8,
            target,
            sel!(openMenu:),
            None,
            false,
        )
    };
    // SAFETY: see `reschedule_timer`.
    unsafe { NSRunLoop::currentRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn simulation_only() -> State {
        let mut settings = Settings::default();
        settings.set_all(false);
        settings.simulate_activity = true;
        settings.timeout_secs = 300;
        let mut state = State::new(settings);
        state.reconcile(false);
        assert!(state.last_error.is_none());
        state
    }

    #[test]
    fn simulation_alone_counts_as_active_and_expires() {
        let mut state = simulation_only();
        assert!(state.is_active());
        assert!(!state.inhibitor.is_active());
        assert!(!state.expire_if_due(now()));
        let deadline = state.deadline().unwrap();
        assert!(state.expire_if_due(deadline));
        assert!(!state.is_active());
        assert!(!state.settings.simulate_activity);
        assert_eq!(state.deadline(), None);
        assert!(!state.simulation.check_due(deadline));
    }

    #[test]
    fn switching_between_simulation_and_assertions_preserves_deadline() {
        let mut state = simulation_only();
        let deadline = state.deadline();
        state.settings.idle = true;
        state.reconcile(false);
        assert!(state.last_error.is_none());
        assert!(state.inhibitor.is_active());
        assert_eq!(state.deadline(), deadline);

        state.settings.simulate_activity = false;
        state.reconcile(false);
        assert!(state.is_active());
        assert!(!state.simulation.is_active());
        assert_eq!(state.deadline(), deadline);

        state.settings.simulate_activity = true;
        state.settings.idle = false;
        state.reconcile(false);
        assert!(!state.inhibitor.is_active());
        assert!(state.simulation.is_active());
        assert_eq!(state.deadline(), deadline);
    }

    #[test]
    fn timeout_changes_restart_simulation_and_never_removes_timeout() {
        let mut state = simulation_only();
        let original = state.deadline().unwrap();
        state.settings.timeout_secs = 600;
        state.reconcile(true);
        assert!(state.deadline().unwrap() > original);
        state.settings.timeout_secs = 0;
        state.reconcile(true);
        assert_eq!(state.deadline(), None);
        assert!(state.is_active());
        assert!(!state.expire_if_due(now() + Duration::from_secs(3600)));
    }

    #[test]
    fn disable_stops_simulation_only_session() {
        let mut state = simulation_only();
        state.settings.set_all(false);
        state.reconcile(false);
        assert!(!state.is_active());
        assert_eq!(state.deadline(), None);
        assert!(
            !state
                .simulation
                .check_due(now() + Duration::from_secs(3600))
        );
    }
}
