//! i14-ui: the on-device interface (status, terminal, Wi-Fi, Bluetooth, settings).
//!
//! Power button: short press = screen on/off; hold 3 s = power off.

use i14_config::Config;
use i14_ui::app::{App, Fonts};
use i14_ui::bt::Bluetooth;
use i14_ui::font::Font;
use i14_ui::input::classify;
use i14_ui::runner::{open_device, Runner, SYSFS};
use i14_ui::screen::{self, Screen};
use i14_ui::system::System;
use i14_ui::wifi::Wifi;

const FONTS: &str = "/usr/share/consolefonts/";

fn fail(msg: String) -> ! {
    eprintln!("i14-ui: {msg}");
    screen::off_for_good();
    std::process::exit(1);
}

fn terminal_enabled_from_env(val: Option<&str>) -> bool {
    val == Some("1")
}

fn stop_bluetooth(bt: &mut Bluetooth) {
    bt.power(false);
    bt.publish();
}

fn main() {
    // Release builds abort on panic, so no cleanup runs: never leave the display on.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        screen::off_for_good();
        default_hook(info);
    }));
    i14_sys::term_signal::install();
    i14_sys::process::ignore(libc::SIGHUP);

    let (screen, canvas) =
        Screen::open("/dev/fb0").unwrap_or_else(|e| fail(format!("/dev/fb0: {e}")));
    let font = |name: &str| {
        [
            name,
            "ter-120n.psf.gz",
            "ter-124b.psf.gz",
            "ter-116n.psf.gz",
            "ter-132b.psf.gz",
        ]
        .into_iter()
        .find_map(|file| Font::open(std::path::Path::new(FONTS).join(file)).ok())
        .unwrap_or_else(|| fail(format!("Geen bruikbaar lettertype in {FONTS}")))
    };
    let fonts = Fonts {
        big: font("ter-132b.psf.gz"),
        mid: font("ter-124b.psf.gz"),
        small: font("ter-120n.psf.gz"),
        term: i14_ui::terminal_ui::TermFonts::load(
            font("ter-120n.psf.gz"),
            std::path::Path::new(FONTS),
        ),
    };
    let devices = classify(SYSFS);
    if devices.power.is_empty() {
        fail("power key input (mtk-kpd) not found".into());
    }
    let open = |p: &String| open_device(p).unwrap_or_else(|e| fail(format!("{p}: {e}")));
    let power = devices.power.iter().map(open).collect();
    let touch = devices.touch.iter().map(open).collect();
    let kbds = devices
        .keyboard
        .iter()
        .map(|p| (open(p), p.clone()))
        .collect();
    let mut app = App::new(
        canvas,
        Box::new(screen),
        fonts,
        Config::load(i14_config::PATH),
        Box::new(Wifi::system()),
        Bluetooth::new(),
        Box::new(System::default()),
    );
    app.cx.terminal_enabled =
        terminal_enabled_from_env(std::env::var("I14_ENABLE_TERMINAL").ok().as_deref());
    let mut runner = Runner::new(app, power, touch, kbds);
    runner.screen_on(true); // show once at start (locked when a PIN is set)
    while !i14_sys::term_signal::requested() {
        runner.loop_once();
    }
    // never leave the display on (stop, error, failed poweroff)
    runner.app.cx.tabs.close_all();
    stop_bluetooth(&mut runner.app.cx.bt);
    screen::off_for_good();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shutdown_publishes_the_radio_off_and_clears_pending_pairing() {
        use std::os::unix::net::UnixStream;
        let (dev, _peer) = UnixStream::pair().unwrap();
        let mut bt =
            Bluetooth::with_opener("test", Box::new(move |_| Ok(Box::new(dev.try_clone()?))));
        let path =
            std::env::temp_dir().join(format!("i14-ui-final-bt-{}.json", std::process::id()));
        bt.state_path = Some(path.clone());
        assert!(bt.power(true));
        bt.pending = Some(i14_ui::bt::Confirm {
            addr: "02:00:00:00:00:01".into(),
            name: "device".into(),
            code: "123456".into(),
            just_works: false,
            until: 0.0,
        });
        let state =
            || serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap()).unwrap();
        bt.publish();
        assert_eq!(state()["pending"]["code"], "123456");
        stop_bluetooth(&mut bt);
        let final_state = state();
        assert_eq!(final_state["on"], false);
        assert!(final_state["pending"].is_null());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn terminal_requires_explicit_opt_in() {
        for val in [None, Some("0"), Some("true"), Some("01")] {
            assert!(!terminal_enabled_from_env(val));
        }
        assert!(terminal_enabled_from_env(Some("1")));
    }
}
