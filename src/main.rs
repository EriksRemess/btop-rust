#![deny(unsafe_op_in_unsafe_fn)]

mod cli;
mod collect;
mod config;
#[cfg(unix)]
mod gpu;
#[cfg(windows)]
#[path = "gpu/windows.rs"]
mod gpu;
mod logger;
mod process_gpu;
mod render;
#[cfg(unix)]
mod terminal;
#[cfg(windows)]
#[path = "terminal/windows.rs"]
mod terminal;
mod theme;
mod units;

#[cfg(unix)]
use std::ffi::{CStr, CString};
use std::io::{self, IsTerminal};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use cli::{Action, Cli};
use collect::Collector;
use config::Config;
use render::{AppState, Renderer};
use terminal::Terminal;

const SIGNAL_QUIT: u32 = 1 << 0;
const SIGNAL_SUSPEND: u32 = 1 << 1;
const SIGNAL_REDRAW: u32 = 1 << 2;
const SIGNAL_RELOAD: u32 = 1 << 3;
static PENDING_SIGNALS: AtomicU32 = AtomicU32::new(0);

#[cfg(unix)]
const SIGHUP: i32 = 1;
#[cfg(unix)]
const SIGINT: i32 = 2;
#[cfg(unix)]
const SIGTERM: i32 = 15;
#[cfg(unix)]
const SIGILL: i32 = 4;
#[cfg(unix)]
const SIGTRAP: i32 = 5;
#[cfg(unix)]
const SIGABRT: i32 = 6;
#[cfg(unix)]
const SIGSEGV: i32 = 11;
#[cfg(unix)]
const SIGWINCH: i32 = 28;
#[cfg(target_os = "linux")]
const SIGBUS: i32 = 7;
#[cfg(target_os = "macos")]
const SIGBUS: i32 = 10;
#[cfg(target_os = "linux")]
const SIGSTOP: i32 = 19;
#[cfg(target_os = "macos")]
const SIGSTOP: i32 = 17;
#[cfg(target_os = "linux")]
const SIGTSTP: i32 = 20;
#[cfg(target_os = "macos")]
const SIGTSTP: i32 = 18;
#[cfg(target_os = "linux")]
const SIGCONT: i32 = 18;
#[cfg(target_os = "macos")]
const SIGCONT: i32 = 19;
#[cfg(target_os = "linux")]
const SIGUSR1: i32 = 10;
#[cfg(target_os = "macos")]
const SIGUSR1: i32 = 30;
#[cfg(target_os = "linux")]
const SIGUSR2: i32 = 12;
#[cfg(target_os = "macos")]
const SIGUSR2: i32 = 31;

struct CollectionClock {
    interval: Duration,
    deadline: Instant,
}

impl CollectionClock {
    fn new(now: Instant, update_ms: u64) -> Self {
        Self {
            interval: Duration::from_millis(update_ms),
            deadline: now,
        }
    }

    fn sync_interval(&mut self, now: Instant, update_ms: u64) {
        let interval = Duration::from_millis(update_ms);
        if self.interval != interval {
            self.interval = interval;
            self.deadline = now + interval;
        }
    }

    fn collection_due(&self, now: Instant) -> bool {
        now >= self.deadline
    }

    fn collection_finished(&mut self, now: Instant) {
        self.deadline = now + self.interval;
    }

    fn input_deadline(&self, now: Instant) -> Instant {
        if self.deadline > now {
            self.deadline
        } else {
            now + self.interval
        }
    }
}

#[cfg(unix)]
extern "C" fn signal_handler(signal: i32) {
    let flag = match signal {
        SIGHUP | SIGINT | SIGTERM => SIGNAL_QUIT,
        SIGTSTP => SIGNAL_SUSPEND,
        SIGCONT | SIGWINCH => SIGNAL_REDRAW,
        SIGUSR2 => SIGNAL_RELOAD,
        _ => 0,
    };
    PENDING_SIGNALS.fetch_or(flag, Ordering::Relaxed);
}

#[cfg(unix)]
extern "C" fn crash_handler(signal_number: i32) {
    // SAFETY: restore_after_crash uses only libc terminal/write calls and a
    // terminal snapshot published before raw mode became active.
    unsafe {
        terminal::restore_after_crash();
        set_signal_handler(signal_number, 0);
        raise_signal(signal_number);
    }
}

#[cfg(unix)]
unsafe fn set_signal_handler(signal_number: i32, handler: usize) -> usize {
    unsafe extern "C" {
        fn signal(signal: i32, handler: usize) -> usize;
    }
    unsafe { signal(signal_number, handler) }
}

#[cfg(unix)]
unsafe fn raise_signal(signal_number: i32) -> i32 {
    unsafe extern "C" {
        fn raise(signal: i32) -> i32;
    }
    unsafe { raise(signal_number) }
}

#[cfg(unix)]
fn install_signal_handlers() -> Result<(), String> {
    for signal_number in [
        SIGHUP, SIGINT, SIGTERM, SIGTSTP, SIGCONT, SIGWINCH, SIGUSR1, SIGUSR2,
    ] {
        if unsafe { set_signal_handler(signal_number, signal_handler as *const () as usize) }
            == usize::MAX
        {
            return Err(format!(
                "could not install handler for signal {signal_number}: {}",
                io::Error::last_os_error()
            ));
        }
    }
    for signal_number in [SIGSEGV, SIGABRT, SIGTRAP, SIGBUS, SIGILL] {
        if unsafe { set_signal_handler(signal_number, crash_handler as *const () as usize) }
            == usize::MAX
        {
            return Err(format!(
                "could not install crash handler for signal {signal_number}: {}",
                io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

#[cfg(windows)]
unsafe extern "system" fn console_control_handler(control: u32) -> i32 {
    // CTRL_C_EVENT, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT,
    // and CTRL_SHUTDOWN_EVENT all request an orderly terminal restoration.
    if control <= 2 || (5..=6).contains(&control) {
        if matches!(control, 2 | 5 | 6) {
            unsafe { terminal::restore_after_crash() };
        }
        PENDING_SIGNALS.fetch_or(SIGNAL_QUIT, Ordering::Relaxed);
        1
    } else {
        0
    }
}

#[cfg(windows)]
fn install_signal_handlers() -> Result<(), String> {
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }
    if unsafe { SetConsoleCtrlHandler(Some(console_control_handler), 1) } == 0 {
        Err(format!(
            "could not install console control handler: {}",
            io::Error::last_os_error()
        ))
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn current_tty() -> Option<String> {
    unsafe extern "C" {
        fn ttyname(fd: i32) -> *const std::os::raw::c_char;
    }
    let name = unsafe { ttyname(0) };
    (!name.is_null()).then(|| {
        unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned()
    })
}

#[cfg(windows)]
fn current_tty() -> Option<String> {
    Some("Windows Console".into())
}

#[cfg(target_os = "linux")]
fn auto_tty_mode(name: Option<&str>) -> bool {
    name.is_some_and(|name| name.starts_with("/dev/tty"))
}

// All normal Darwin terminal sessions use /dev/ttysNNN. Unlike Linux
// /dev/ttyN virtual consoles, these are full truecolor Unicode PTYs.
#[cfg(target_os = "macos")]
fn auto_tty_mode(_name: Option<&str>) -> bool {
    false
}

#[cfg(windows)]
fn auto_tty_mode(_name: Option<&str>) -> bool {
    false
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            logger::error(&error);
            eprintln!("\x1b[1;31merror:\x1b[0m {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<u8, String> {
    let runtime_started = Instant::now();
    let cli = Cli::parse(std::env::args().skip(1))?;
    match cli.action {
        Some(Action::Help) => {
            cli::print_usage();
            return Ok(0);
        }
        Some(Action::Version { verbose }) => {
            cli::print_version(verbose);
            return Ok(0);
        }
        Some(Action::DefaultConfig) => {
            print!("{}", Config::default_file());
            return Ok(0);
        }
        Some(Action::Diagnostics) => {
            print!("{}", collect::diagnostics());
            print!("{}", gpu::diagnostics());
            return Ok(0);
        }
        None => {}
    }

    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        return Err("btoprs requires an interactive terminal".into());
    }

    let mut config = Config::load(cli.config_file.as_deref())?;
    config.apply_cli(&cli);
    let tty_name = current_tty();
    apply_auto_tty_mode(&mut config, &cli, tty_name.as_deref());
    logger::init();
    logger::set_level(config.value("log_level").unwrap_or("WARNING"), cli.debug);
    if cli.debug {
        logger::debug("Running in DEBUG mode!");
    }
    logger::info(&format!(
        "Logger set to {}",
        if cli.debug {
            "DEBUG"
        } else {
            config.value("log_level").unwrap_or("WARNING")
        }
    ));
    for warning in &config.warnings {
        logger::warning(warning);
    }
    ensure_utf8_locale(cli.force_utf)?;
    install_signal_handlers()?;
    if let Err(error) = theme::install_missing_themes(config.themes_dir.as_deref()) {
        logger::warning(&format!("Could not install bundled themes: {error}"));
    }
    let mut terminal = Terminal::enter(!config.disable_mouse, config.terminal_sync)?;
    if let Some(tty_name) = tty_name.as_deref() {
        logger::info(&format!("Running on {tty_name}"));
    }
    if cli.force_tty.is_some() {
        logger::debug("TTY mode set via command line");
    } else if config.bool_value("force_tty").unwrap_or(false) {
        logger::debug("TTY mode set via config");
    } else if auto_tty_mode(tty_name.as_deref()) {
        logger::debug("Auto detect real TTY");
    }
    logger::debug(&format!("TTY mode enabled: {}", config.tty_mode));
    let mut collector = Collector::new(&config)?;
    let mut renderer = Renderer::new();
    let mut app = AppState::new(config);
    app.set_debug(cli.debug);
    let mut collection_clock = CollectionClock::new(Instant::now(), app.config.update_ms);

    let exit_code = 'main: loop {
        logger::set_level(
            app.config.value("log_level").unwrap_or("WARNING"),
            cli.debug,
        );
        match handle_pending_signals(&mut terminal, &mut app, &cli)? {
            SignalOutcome::Quit => break 'main 0,
            SignalOutcome::Redraw | SignalOutcome::None => {}
        }
        let now = Instant::now();
        collection_clock.sync_interval(now, app.config.update_ms);
        let size = terminal.size()?;
        let collection_requested = app.take_collection_request();
        if app.should_collect() && (collection_requested || collection_clock.collection_due(now)) {
            let sample = collector.collect(&app.config, app.detailed_pids())?;
            app.update(sample);
            collection_clock.collection_finished(Instant::now());
        }
        terminal.draw(&renderer.render(size, &mut app))?;

        let deadline = collection_clock.input_deadline(Instant::now());
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait = (deadline - now).min(Duration::from_millis(100));
            match terminal.read_key(wait)? {
                Some(key) => {
                    if key == terminal::Key::CtrlR {
                        if let Err(error) = reload_config(&mut app, &cli, tty_name.as_deref()) {
                            logger::warning(&format!("Could not reload configuration: {error}"));
                        }
                        terminal
                            .apply_settings(!app.config.disable_mouse, app.config.terminal_sync)?;
                        app.needs_redraw = true;
                        break;
                    }
                    if key == terminal::Key::CtrlZ {
                        terminal.leave()?;
                        suspend_process()?;
                        terminal =
                            Terminal::enter(!app.config.disable_mouse, app.config.terminal_sync)?;
                        app.needs_redraw = true;
                        break;
                    }
                    if app.handle_key(key) {
                        break 'main 0;
                    }
                    terminal.apply_settings(!app.config.disable_mouse, app.config.terminal_sync)?;
                    if app.needs_redraw {
                        app.needs_redraw = false;
                        break;
                    }
                }
                None => thread::yield_now(),
            }
            match handle_pending_signals(&mut terminal, &mut app, &cli)? {
                SignalOutcome::Quit => break 'main 0,
                SignalOutcome::Redraw => break,
                SignalOutcome::None => {}
            }
        }
    };
    terminal.leave()?;
    logger::info(&format!(
        "Quitting! Runtime: {}",
        units::duration(runtime_started.elapsed().as_secs())
    ));
    app.config
        .save()
        .map_err(|error| format!("could not save configuration: {error}"))?;
    Ok(exit_code)
}

fn apply_auto_tty_mode(config: &mut Config, cli: &Cli, tty_name: Option<&str>) {
    if cli.force_tty.is_none() && !config.tty_mode && auto_tty_mode(tty_name) {
        config.tty_mode = true;
    }
}

fn reload_config(app: &mut AppState, cli: &Cli, tty_name: Option<&str>) -> Result<(), String> {
    // Load into a temporary copy so a malformed or unreadable file cannot
    // partially replace the live settings.
    let mut reloaded = app.config.clone();
    reloaded.reload()?;
    reloaded.apply_cli(cli);
    apply_auto_tty_mode(&mut reloaded, cli, tty_name);
    app.replace_config(reloaded);
    Ok(())
}

#[cfg(unix)]
fn ensure_utf8_locale(force: bool) -> Result<(), String> {
    unsafe extern "C" {
        fn setlocale(
            category: i32,
            locale: *const std::os::raw::c_char,
        ) -> *mut std::os::raw::c_char;
    }
    #[cfg(target_os = "linux")]
    const LC_ALL: i32 = 6;
    #[cfg(target_os = "macos")]
    const LC_ALL: i32 = 0;
    let set = |locale: &str| -> Option<String> {
        let locale = CString::new(locale).ok()?;
        let selected = unsafe { setlocale(LC_ALL, locale.as_ptr()) };
        (!selected.is_null()).then(|| {
            unsafe { CStr::from_ptr(selected) }
                .to_string_lossy()
                .into_owned()
        })
    };
    if set("").is_some_and(|locale| locale_is_utf8(&locale) && !locale.contains(';')) {
        return Ok(());
    }
    for variable in ["LANG", "LC_ALL", "LC_CTYPE"] {
        if let Ok(locale) = std::env::var(variable)
            && locale_is_utf8(&locale)
            && set(&locale).is_some()
        {
            return Ok(());
        }
    }
    if force {
        Ok(())
    } else {
        Err("No UTF-8 locale detected!\nUse --force-utf argument to force start if you're sure your terminal can handle it.".into())
    }
}

#[cfg(windows)]
fn ensure_utf8_locale(_force: bool) -> Result<(), String> {
    Ok(())
}

#[cfg(any(unix, test))]
fn locale_is_utf8(locale: &str) -> bool {
    locale
        .replace('-', "")
        .to_ascii_uppercase()
        .ends_with("UTF8")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignalOutcome {
    None,
    Redraw,
    Quit,
}

fn handle_pending_signals(
    terminal: &mut Terminal,
    app: &mut AppState,
    cli: &Cli,
) -> Result<SignalOutcome, String> {
    let pending = PENDING_SIGNALS.swap(0, Ordering::Relaxed);
    if pending & SIGNAL_QUIT != 0 {
        return Ok(SignalOutcome::Quit);
    }
    let mut redraw = pending & SIGNAL_REDRAW != 0;
    if pending & SIGNAL_RELOAD != 0 {
        if let Err(error) = reload_config(app, cli, current_tty().as_deref()) {
            logger::warning(&format!("Could not reload configuration: {error}"));
        }
        terminal.apply_settings(!app.config.disable_mouse, app.config.terminal_sync)?;
        redraw = true;
    }
    if pending & SIGNAL_SUSPEND != 0 {
        terminal.leave()?;
        suspend_process()?;
        *terminal = Terminal::enter(!app.config.disable_mouse, app.config.terminal_sync)?;
        redraw = true;
    }
    if redraw {
        app.needs_redraw = true;
        Ok(SignalOutcome::Redraw)
    } else {
        Ok(SignalOutcome::None)
    }
}

#[cfg(unix)]
fn suspend_process() -> Result<(), String> {
    unsafe extern "C" {
        fn raise(signal: i32) -> i32;
    }
    if unsafe { raise(SIGSTOP) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error().to_string())
    }
}

#[cfg(windows)]
fn suspend_process() -> Result<(), String> {
    // Windows has no job-control equivalent to SIGTSTP/SIGCONT. Ctrl+Z is
    // therefore accepted as a no-op so it cannot leave the console half reset.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{CollectionClock, auto_tty_mode, locale_is_utf8};
    use std::time::{Duration, Instant};

    #[test]
    fn configuration_reload_requests_fresh_data_and_preserves_cli_overrides() {
        let path =
            std::env::temp_dir().join(format!("btoprs-reload-data-{}.conf", std::process::id()));
        let cleanup = std::mem::DropGuard::new(path, |path| {
            let _ = std::fs::remove_file(path);
        });
        std::fs::write(&*cleanup, "update_ms = 86400000\nnet_iface = \"old0\"\n").unwrap();
        let cli = crate::Cli {
            filter: Some("worker".into()),
            ..crate::Cli::default()
        };
        let mut app = crate::AppState::new(crate::Config::load(Some(&cleanup)).unwrap());
        std::fs::write(&*cleanup, "update_ms = 86400000\nnet_iface = \"new0\"\n").unwrap();
        super::reload_config(&mut app, &cli, None).unwrap();
        assert_eq!(app.config.net_iface.as_deref(), Some("new0"));
        assert_eq!(app.config.process_filter, "worker");
        assert!(app.take_collection_request());
        std::fs::write(&*cleanup, [0xff]).unwrap();
        assert!(super::reload_config(&mut app, &cli, None).is_err());
        assert_eq!(app.config.net_iface.as_deref(), Some("new0"));
        assert_eq!(app.config.process_filter, "worker");
        assert!(!app.take_collection_request());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn configuration_reload_keeps_automatic_console_mode() {
        let path =
            std::env::temp_dir().join(format!("btoprs-reload-tty-{}.conf", std::process::id()));
        let cleanup = std::mem::DropGuard::new(path, |path| {
            let _ = std::fs::remove_file(path);
        });
        std::fs::write(&*cleanup, "force_tty = false\n").unwrap();
        let mut app = crate::AppState::new(crate::Config::load(Some(&cleanup)).unwrap());
        app.config.tty_mode = true;
        for (override_mode, expected) in [(None, true), (Some(false), false), (Some(true), true)] {
            let cli = crate::Cli {
                force_tty: override_mode,
                ..crate::Cli::default()
            };
            super::reload_config(&mut app, &cli, Some("/dev/tty1")).unwrap();
            assert_eq!(app.config.tty_mode, expected, "{override_mode:?}");
        }
    }

    #[cfg(unix)]
    pub(crate) fn with_empty_env(test_name: &str, variables: &[&str], check: impl FnOnce()) {
        if std::env::var_os("BTOPRS_EMPTY_ENV_TEST_CHILD").is_some() {
            check();
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name, "--nocapture"])
            .env("BTOPRS_EMPTY_ENV_TEST_CHILD", "1")
            .envs(variables.iter().map(|name| (name, "")))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn initializes_all_locale_categories() {
        // setlocale is process-global, so test it in a child with no other tests.
        if std::env::var_os("BTOPRS_LOCALE_TEST_CHILD").is_some() {
            super::ensure_utf8_locale(false).unwrap();
            unsafe extern "C" {
                fn setlocale(
                    category: i32,
                    locale: *const std::ffi::c_char,
                ) -> *mut std::ffi::c_char;
            }
            #[cfg(target_os = "linux")]
            let categories = [0, 2]; // LC_CTYPE, LC_TIME
            #[cfg(target_os = "macos")]
            let categories = [2, 5];
            for category in categories {
                let value = unsafe { setlocale(category, std::ptr::null()) };
                assert!(!value.is_null());
                let locale = unsafe { std::ffi::CStr::from_ptr(value) }.to_str().unwrap();
                assert!(locale_is_utf8(locale), "category {category}: {locale}");
            }
            return;
        }
        let locale = if cfg!(target_os = "macos") {
            "en_US.UTF-8"
        } else {
            "C.UTF-8"
        };
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::initializes_all_locale_categories",
                "--nocapture",
            ])
            .env("BTOPRS_LOCALE_TEST_CHILD", "1")
            .env("LC_ALL", locale)
            .env("LANG", locale)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn recognizes_the_utf8_locale_spellings_used_by_btop() {
        assert!(locale_is_utf8("lv_LV.UTF-8"));
        assert!(locale_is_utf8("C.utf8"));
        assert!(!locale_is_utf8("C"));
        assert!(!locale_is_utf8("en_US.ISO-8859-1"));
    }

    #[test]
    fn input_redraws_do_not_advance_the_collection_clock() {
        let started = Instant::now();
        let mut clock = CollectionClock::new(started, 1_000);
        assert!(clock.collection_due(started));

        clock.collection_finished(started);
        for elapsed_ms in [1, 10, 100, 250, 500, 999] {
            assert!(
                !clock.collection_due(started + Duration::from_millis(elapsed_ms)),
                "an input redraw at {elapsed_ms}ms must not collect a new sample"
            );
        }
        assert!(clock.collection_due(started + Duration::from_millis(1_000)));
    }

    #[test]
    fn changing_update_ms_restarts_the_collection_interval() {
        let started = Instant::now();
        let mut clock = CollectionClock::new(started, 1_000);
        clock.collection_finished(started);

        let changed = started + Duration::from_millis(400);
        clock.sync_interval(changed, 2_000);
        assert!(!clock.collection_due(changed + Duration::from_millis(1_999)));
        assert!(clock.collection_due(changed + Duration::from_millis(2_000)));
    }

    #[test]
    fn auto_tty_mode_matches_btop_real_console_detection() {
        #[cfg(target_os = "linux")]
        {
            assert!(auto_tty_mode(Some("/dev/tty1")));
            assert!(auto_tty_mode(Some("/dev/ttyS0")));
        }
        #[cfg(target_os = "macos")]
        {
            assert!(!auto_tty_mode(Some("/dev/ttys001")));
            assert!(!auto_tty_mode(Some("/dev/tty")));
        }
        assert!(!auto_tty_mode(Some("/dev/pts/4")));
        assert!(!auto_tty_mode(None));
    }
}
