//! Scenario tests: the real engine in a fake world. The first modules are the original lab
//! suite, with the same situations and the same log phrases; the last ones cover rules added
//! for other machines (missing capabilities, blocked ping, VPNs, sleep, restarts).

mod sim;

use netwatcher::config::Settings;
use netwatcher::db::{Entry, FailedRadios};
use netwatcher::state::State;
use netwatcher::types::Caps;
use sim::*;

/// A world with levels set and the laptop on `on`.
fn world(levels: &[(&str, i32)], on: &str) -> World {
    let mut w = World::new();
    w.levels(levels);
    w.join(on);
    w
}

/// Lab settings with the speed check on.
fn speed_cfg() -> Settings {
    let mut s = Rig::settings();
    s.speedn = 3;
    s
}

/// Lab settings with the name group and the lab's short timers.
fn home_cfg() -> Settings {
    let mut s = Rig::settings();
    s.home_names = vec![MAIN.into(), OTHER.into()];
    (s.home_check, s.home_down, s.home_every) = (3.0, 20.0, 15.0);
    s
}

fn record(bssid: &str, fails: u32) -> FailedRadios {
    let mut db = FailedRadios::memory();
    db.put(Entry { bssid: bssid.into(), fails, until: 0, why: "no-connection".into() });
    db
}

fn all_dead(w: &mut World) {
    w.aps.iter_mut().for_each(|a| a.alive = false);
}

fn all_alive(w: &mut World) {
    w.aps.iter_mut().for_each(|a| a.alive = true);
}

mod moving {
    use super::*;

    #[test]
    fn stronger() {
        let mut r = Rig::start(world(&[(A, -45)], A), Rig::settings());
        r.until(&format!("now on {B}"), 50.0);
        r.assert_on(B);
    }

    #[test]
    fn refuses() {
        let mut w = world(&[(A, -45)], A);
        w.ap(B).deny = true;
        let mut r = Rig::start(w, Rig::settings());
        r.until(&format!("radio {B} failed (no-connection), time 1: left alone for 10 min"), 90.0);
        r.run_for(12.0);
        r.assert_on(A);
        assert_eq!(r.fails(B), 1);
        assert!(r.kept_off(MAIN, B));
        r.assert_never(OTHER);
    }

    #[test]
    fn deadbox() {
        let mut w = world(&[(A, -45)], A);
        w.ap(B).alive = false;
        let mut r = Rig::start(w, Rig::settings());
        r.until(&format!("nothing better works: back to {A}"), 70.0);
        r.run_for(15.0);
        r.assert_on(A);
        assert_eq!(r.fails(B), 1);
    }

    #[test]
    fn dies() {
        let mut r = Rig::start(world(&[(A, -35)], B), Rig::settings());
        r.run_for(25.0);
        r.assert_never("trying");
        r.w.borrow_mut().ap(B).alive = false;
        r.until(&format!("now on {A}"), 80.0);
        r.assert_on(A);
        assert_eq!(r.fails(B), 1);
    }

    #[test]
    fn flaky() {
        let mut w = world(&[(A, -35)], B);
        for i in 0..20 {
            let t = 25.0 + 9.0 * i as f64;
            w.after(t, |w| w.ap(B).alive = false);
            w.after(t + 5.0, |w| w.ap(B).alive = true);
        }
        let mut r = Rig::start(w, Rig::settings());
        r.until(&format!("now on {A}"), 175.0);
        assert_eq!(r.fails(B), 1);
    }

    #[test]
    fn retest() {
        let mut w = world(&[(A, -45)], A);
        w.ap(B).deny = true;
        let mut r = Rig::start_with(w, Rig::settings(), record(B, 3), State::memory());
        r.until(&format!("radio {B} failed"), 60.0);
        assert_eq!(r.fails(B), 4);
        assert_eq!(r.count("left alone for 640 min"), 1);
        r.run_for(14.0);
        assert!(r.kept_off(MAIN, B));

        let mut w = world(&[(A, -45)], A);
        w.keep_off.insert(MAIN.into(), vec![netwatcher::types::Bssid::parse(B).unwrap()]);
        let mut cfg = Rig::settings();
        cfg.clean = 20;
        let mut r = Rig::start_with(w, cfg, record(B, 4), State::memory());
        r.until(&format!("now on {B}"), 60.0);
        r.until("10 clean minutes, its failures are forgotten", 80.0);
        assert_eq!(r.fails(B), 0);
    }

    #[test]
    fn hotspot() {
        let mut r = Rig::start(world(&[], HOT), Rig::settings());
        r.run_for(25.0);
        r.w.borrow_mut().ap(HOT).alive = false;
        r.until("still no internet after reconnecting", 90.0);
        r.run_for(12.0);
        assert!(!r.kept_off(HOTSPOT, HOT), "the only radio must never be locked out");
        r.w.borrow_mut().ap(HOT).alive = true;
        r.run_for(20.0);
        r.assert_on(HOT);
    }

    #[test]
    fn quiet() {
        let mut r = Rig::start(world(&[(A, -35)], B), Rig::settings());
        r.run_for(70.0);
        r.assert_on(B);
        r.assert_never("trying");
    }

    #[test]
    fn clockback() {
        let mut cfg = Rig::settings();
        (cfg.good, cfg.look) = (-20, 20.0);
        let mut r = Rig::start(world(&[(A, -50)], B), cfg);
        r.run_for(22.0);
        {
            let mut w = r.w.borrow_mut();
            w.wall -= 86400;
            w.levels(&[(B, -45), (A, -27)]);
        }
        r.until(&format!("trying {A}"), 60.0);
        r.assert_on(A);
    }
}

mod who_is_at_fault {
    use super::*;

    #[test]
    fn upstream() {
        let mut r = Rig::start(world(&[(A, -35)], B), Rig::settings());
        r.run_for(25.0);
        r.w.borrow_mut().upstream = false;
        r.until("the router answers, the internet does not: not this radio's fault", 40.0);
        r.assert_on(B);
        assert!(r.e.db().entries().is_empty());
    }

    #[test]
    fn an_outage_that_ends_blames_nobody_afterwards() {
        let mut w = world(&[(A, -35)], B);
        w.after(25.0, |w| w.upstream = false);
        w.after(145.0, |w| w.upstream = true);
        let mut r = Rig::start(w, Rig::settings());
        r.run_for(900.0);
        assert!(r.count("not this radio's fault") >= 1);
        assert!(r.e.db().entries().is_empty(), "log:\n{}", r.log());
        r.assert_on(B);
    }

    #[test]
    fn qrouter() {
        let mut w = world(&[], B);
        w.router_ignores = true;
        let mut r = Rig::start(w, Rig::settings());
        let (rc, q) = r.e.diagnose_once();
        assert_eq!(rc, 0);
        assert!(q.starts_with("router answered 0 of 15, internet yes"), "{q}");
    }

    #[test]
    fn busy() {
        let mut w = world(&[(A, -35)], B);
        w.tx_rate = 200_000.0;
        w.after(20.0, |w| w.half_loss = true);
        let mut r = Rig::start(w, Rig::settings());
        r.until("a full line, not the radio", 200.0);
        r.assert_on(B);
        assert_eq!(r.fails(B), 0);
    }

    #[test]
    fn notbusy() {
        let mut w = world(&[(A, -35)], B);
        w.after(20.0, |w| w.half_loss = true);
        let mut r = Rig::start(w, Rig::settings());
        r.until(&format!("radio {B} failed (drops)"), 200.0);
        r.assert_never("a full line");
    }

    #[test]
    fn busydead() {
        let mut w = world(&[(A, -35)], B);
        w.tx_rate = 200_000.0;
        w.after(20.0, |w| w.ap(B).alive = false);
        let mut r = Rig::start(w, Rig::settings());
        r.until(&format!("now on {A}"), 150.0);
        assert_eq!(r.fails(B), 1);
        r.assert_never("a full line");
    }
}

mod card {
    use super::*;

    #[test]
    fn drvcard() {
        let mut w = world(&[(A, -35)], B);
        w.on_reset = Some(all_alive);
        w.after(25.0, |w| {
            all_dead(w);
            let t = w.mono;
            w.kernel.push((t + 30.0, "lab-card: firmware failed".into()));
        });
        let mut r = Rig::start(w, Rig::settings());
        r.until("after the driver reset: internet back", 240.0);
        assert_eq!(r.w.borrow().resets, [1]);
    }

    #[test]
    fn drvfine() {
        let mut w = world(&[(A, -35)], B);
        w.after(25.0, all_dead);
        let mut r = Rig::start(w, Rig::settings());
        r.until("driver looks fine", 240.0);
        assert!(r.w.borrow().resets.is_empty());
    }

    #[test]
    fn drvdown() {
        let mut w = world(&[(A, -35)], B);
        w.on_reset = Some(|w| w.iface_present = true);
        w.after(25.0, |w| w.iface_present = false);
        let mut cfg = Rig::settings();
        cfg.notup = 20;
        let mut r = Rig::start(w, cfg);
        r.until("after the driver reset: internet back", 150.0);
        assert_eq!(r.w.borrow().resets, [1]);
        assert_eq!(r.count("not connected for 20 s: reconnecting"), 1);
        assert_eq!(r.count("the interface wlant is gone"), 1);
    }

    #[test]
    fn drvrfkill() {
        let mut w = world(&[(A, -35)], B);
        w.after(25.0, |w| w.radio_off = true);
        let mut cfg = Rig::settings();
        cfg.notup = 20;
        let mut r = Rig::start(w, cfg);
        r.run_for(600.0);
        assert_eq!(r.count("switched off"), 1, "one line, not one every 90 s");
        assert_eq!(r.w.borrow().reconnects, 0);
        assert!(r.w.borrow().resets.is_empty());
    }

    #[test]
    fn drvlimit() {
        let mut w = world(&[(A, -35)], B);
        w.after(25.0, all_dead);
        for i in 0..20 {
            w.kernel.push((25.0 + 60.0 * i as f64, "lab-card: firmware failed".into()));
        }
        let mut cfg = Rig::settings();
        (cfg.drvgap, cfg.drvpause) = (900, 900);
        let mut r = Rig::start(w, cfg);
        r.until("left alone until", 900.0);
        assert_eq!(r.w.borrow().resets, [1, 2]);
    }

    #[test]
    fn a_lost_default_route_is_put_back() {
        let mut w = world(&[(A, -35)], B);
        w.on_reset = Some(|w| {
            w.iface_present = true;
            w.route_lost = true;
        });
        w.after(25.0, |w| w.iface_present = false);
        let mut cfg = Rig::settings();
        cfg.notup = 20;
        let mut r = Rig::start(w, cfg);
        r.until("the default route was lost", 150.0);
        r.until("internet back", 10.0);
    }

    #[test]
    fn a_lost_default_route_is_put_back_when_the_link_returns_late() {
        let mut w = world(&[(A, -35)], B);
        w.on_reset = Some(|w| {
            w.iface_present = true;
            w.route_lost = true;
            w.aps.iter_mut().for_each(|a| a.deny = true);
            w.after(75.0, |w| w.aps.iter_mut().for_each(|a| a.deny = false));
        });
        w.after(25.0, |w| w.iface_present = false);
        let mut cfg = Rig::settings();
        cfg.notup = 40;
        let mut r = Rig::start(w, cfg);
        r.until("after the driver reset: still no internet", 250.0);
        r.until("the default route was lost", 60.0);
        r.run_for(60.0);
        assert_eq!(r.w.borrow().resets, [1]);
        assert!(r.e.db().entries().is_empty(), "log:\n{}", r.log());
    }

    #[test]
    fn a_restart_keeps_the_ladder_and_the_pause() {
        let mut w = world(&[], B);
        all_dead(&mut w);
        w.scan_refused = true;
        let mut r = Rig::start(w, Rig::settings());
        r.until("after the driver reset: still no internet", 400.0);
        assert_eq!(r.w.borrow().resets, [1]);
        let mut r2 = Rig::attach(r.w.clone(), Rig::settings(), FailedRadios::memory(), r.e.state().clone());
        r2.until("level 2", 500.0);
        r2.run_for(80.0);
        let mut r3 = Rig::attach(r.w.clone(), Rig::settings(), FailedRadios::memory(), r2.e.state().clone());
        r3.until("left alone until", 500.0);
        assert_eq!(r.w.borrow().resets, [1, 2]);
    }

    #[test]
    fn an_interrupted_reset_is_finished_at_start() {
        let mut state = State::memory();
        state.reset_marker = Some("adapter".into());
        let r = Rig::start_with(world(&[], B), Rig::settings(), FailedRadios::memory(), state);
        assert_eq!(r.count("finishing an interrupted reset: adapter turned on"), 1);
        assert_eq!(r.w.borrow().finished, ["adapter"]);
        assert_eq!(r.e.state().reset_marker, None);
    }

    #[test]
    fn a_reset_that_leaves_the_card_off_is_remembered_until_it_is_back() {
        let mut w = world(&[], B);
        w.on_reset = Some(|w| w.radio_off = true);
        w.scan_refused = true;
        w.after(25.0, all_dead);
        let mut r = Rig::start(w, Rig::settings());
        r.until("driver reset: ", 200.0);
        assert!(r.e.state().reset_marker.is_some());
        {
            let mut w = r.w.borrow_mut();
            w.radio_off = false;
            all_alive(&mut w);
        }
        r.run_for(30.0);
        assert_eq!(r.e.state().reset_marker, None);
    }

    #[test]
    fn leaving_coverage_never_resets_the_card() {
        let mut w = world(&[], B);
        w.after(60.0, |w| w.aps.iter_mut().for_each(|a| a.on_air = false));
        let mut r = Rig::start(w, Rig::settings());
        r.run_for(700.0);
        r.w.borrow_mut().resets.clear();
        r.run_for(3600.0);
        assert!(r.w.borrow().resets.is_empty(), "log:\n{}", r.log());
    }

    #[test]
    fn a_busy_scan_is_not_a_refusal() {
        let mut w = world(&[], B);
        w.scan_busy = true;
        w.after(25.0, all_dead);
        let mut r = Rig::start(w, Rig::settings());
        r.run_for(400.0);
        r.assert_never("refuses to scan");
        assert!(r.w.borrow().resets.is_empty(), "log:\n{}", r.log());
    }
}

mod speed_check {
    use super::*;

    fn speeds(w: &mut World, list: &[(&str, u64, u64)]) {
        w.speeds = list.iter().map(|(b, d, u)| (b.to_string(), (*d, *u))).collect();
    }

    fn tested(r: &Rig, b: &str) -> usize {
        r.w.borrow().tested.iter().filter(|t| *t == b).count()
    }

    #[test]
    fn speed() {
        let mut w = world(&[(B, -35)], A);
        speeds(&mut w, &[(A, 300_000, 5_000), (B, 200_000, 60_000), (C, 900_000, 900_000)]);
        let mut r = Rig::start(w, speed_cfg());
        r.until(&format!("speed check of '{MAIN}': using {B}"), 120.0);
        r.assert_on(B);
        assert!(tested(&r, A) >= 1 && tested(&r, B) >= 1);
        assert_eq!(tested(&r, C), 0);
    }

    #[test]
    fn speedback() {
        let mut w = world(&[(B, -35)], A);
        speeds(&mut w, &[(A, 100_000, 5_000), (B, 200_000, 60_000)]);
        let mut r = Rig::start(w, speed_cfg());
        r.until("using", 120.0);
        r.run_for(6.0);
        r.w.borrow_mut().join(A);
        r.until("back to the speed check's pick", 40.0);
        r.run_for(20.0);
        r.assert_on(B);
    }

    #[test]
    fn speeddeny() {
        let mut w = world(&[(B, -35)], B);
        w.ap(A).deny = true;
        // A third radio of the name, so there is still something to compare.
        w.ap(C).ssid = MAIN.into();
        w.ap(C).level = -40;
        speeds(&mut w, &[(A, 900_000, 90_000), (B, 100_000, 10_000), (C, 90_000, 9_000)]);
        let mut r = Rig::start(w, speed_cfg());
        r.until(&format!("speed check of '{MAIN}': using {B}"), 120.0);
        assert_eq!(r.count(&format!("speed check: {A} did not take the laptop")), 1);
        assert_eq!((r.fails(A), tested(&r, A)), (1, 0));
    }

    #[test]
    fn newnet() {
        let mut w = world(&[(A, -45), (B, -48)], C);
        speeds(&mut w, &[(A, 300_000, 5_000), (B, 200_000, 60_000)]);
        let mut cfg = speed_cfg();
        (cfg.good, cfg.look, cfg.look1) = (-30, 1.0, 1.0);
        let mut r = Rig::start(w, cfg);
        r.until(&format!("speed check of '{OTHER}'"), 60.0);
        r.run_for(15.0);
        r.w.borrow_mut().wall += 7200;
        r.w.borrow_mut().join(A);
        r.until(&format!("speed check of '{MAIN}': using {B}"), 90.0);
        r.assert_never("weak signal");
    }

    #[test]
    fn netduring() {
        let mut w = world(&[(B, -35)], C);
        speeds(&mut w, &[(A, 300_000, 5_000), (B, 200_000, 60_000)]);
        let mut cfg = speed_cfg();
        (cfg.good, cfg.look, cfg.look1) = (-20, 1.0, 1.0);
        // The user changes network during the look (it starts at about 16 s).
        w.after(18.0, |w| w.join(A));
        let mut r = Rig::start(w, cfg);
        r.until("during the look: left as it is", 60.0);
        r.until(&format!("speed check of '{MAIN}': using {B}"), 90.0);
        r.assert_never(&format!("back to {C}"));
        assert_eq!((r.fails(A), r.fails(B), r.fails(C)), (0, 0, 0));
    }

    #[test]
    fn a_network_change_during_the_check_leaves_the_new_one_its_own() {
        let mut w = world(&[(B, -35)], C);
        speeds(&mut w, &[(A, 300_000, 5_000), (B, 200_000, 60_000)]);
        w.after(13.0, |w| w.join(A)); // during the scan of the first network's speed check
        let mut r = Rig::start(w, speed_cfg());
        r.until(&format!("speed check of '{OTHER}' stopped"), 60.0);
        r.until(&format!("speed check of '{MAIN}': using {B}"), 90.0);
    }

    #[test]
    fn a_portal_does_not_use_up_the_check() {
        let mut w = world(&[(B, -35)], A);
        speeds(&mut w, &[(A, 300_000, 5_000), (B, 200_000, 60_000)]);
        // Before login: ping blocked, TCP accepted by the portal, no real HTTPS.
        w.icmp_blocked = true;
        w.https_ok = false;
        w.after(300.0, |w| w.https_ok = true);
        let mut r = Rig::start(w, speed_cfg());
        r.run_for(290.0);
        assert_eq!(r.count("waits until the internet answers"), 1);
        assert!(r.w.borrow().tested.is_empty());
        r.until(&format!("speed check of '{MAIN}': using {B}"), 120.0);
    }

    #[test]
    fn a_restart_does_not_test_the_same_network_again() {
        let mut state = State::memory();
        (state.sp_net, state.sp_win) = (Some(MAIN.into()), Some(B.into()));
        let mut r = Rig::start_with(world(&[], B), speed_cfg(), FailedRadios::memory(), state);
        r.run_for(120.0);
        r.assert_never("speed check of");
        r.assert_on(B);
    }
}

mod name_groups {
    use super::*;

    #[test]
    fn homestronger() {
        let mut r = Rig::start(world(&[(A, -50), (B, -50)], B), home_cfg());
        r.until(&format!("home: on '{OTHER}' ({C}): internet yes"), 60.0);
        r.assert_on(C);
    }

    #[test]
    fn homedown() {
        let mut w = world(&[(C, -50)], B);
        w.after(8.0, |w| {
            w.ap(A).alive = false;
            w.ap(B).alive = false;
        });
        let mut r = Rig::start(w, home_cfg());
        r.until(&format!("home: on '{OTHER}' ({C}): internet yes"), 180.0);
        r.assert_on(C);
    }

    #[test]
    fn homeback() {
        let mut w = world(&[(A, -50), (B, -50)], B);
        w.ap(C).alive = false;
        let mut r = Rig::start(w, home_cfg());
        r.until("left alone for 40 min", 90.0);
        r.run_for(60.0);
        assert_eq!(r.count("switching from"), 1);
        assert_ne!(r.w.borrow().on(), Some(C));
    }

    #[test]
    fn homevmfail() {
        let mut w = world(&[(A, -50), (B, -50)], B);
        w.switch_fails = true;
        let mut r = Rig::start(w, home_cfg());
        r.until("could not be moved", 60.0);
        r.assert_on(B);
    }

    #[test]
    fn homeaway() {
        let mut r = Rig::start(world(&[], HOT), home_cfg());
        r.run_for(120.0);
        assert_eq!(r.count("home: "), 1);
        r.assert_on(HOT);
    }

    #[test]
    fn no_switch_when_the_line_is_down() {
        let mut w = world(&[], B);
        w.after(20.0, |w| w.upstream = false);
        let mut r = Rig::start(w, home_cfg());
        r.run_for(900.0);
        r.assert_never("switching from");
    }

    #[test]
    fn no_switch_on_a_stack_where_name_groups_are_off() {
        let mut w = world(&[], B);
        w.caps = Caps::link_health("the stack manages the radios itself");
        w.name_visible = true;
        w.after(8.0, |w| {
            w.ap(A).alive = false;
            w.ap(B).alive = false;
        });
        let mut r = Rig::start(w, home_cfg());
        r.run_for(600.0);
        r.assert_never("home: ");
    }

    #[test]
    fn three_names_pick_the_strongest_other() {
        let mut cfg = home_cfg();
        cfg.home_names.push(HOTSPOT.into());
        let mut r = Rig::start(world(&[(A, -60), (B, -60), (C, -45), (HOT, -30)], B), cfg);
        r.until("home: switching from", 60.0);
        r.run_for(5.0);
        r.assert_on(HOT);
    }
}

mod missing_capabilities {
    use super::*;

    #[test]
    fn without_steering_it_reconnects_and_never_tries_radios() {
        let mut w = world(&[(A, -35)], B);
        w.caps = Caps { list_radios: false, steer: false, keep_off: false, ..Caps::full() };
        w.after(25.0, |w| w.ap(B).alive = false);
        let mut r = Rig::start(w, Rig::settings());
        r.until("nothing else works: reconnecting", 90.0);
        r.run_for(1500.0);
        r.assert_never("trying");
        assert_eq!(r.count("features off"), 1);
    }

    #[test]
    fn without_a_keep_off_list_it_leaves_a_bad_radio_the_os_returns_to() {
        let mut w = world(&[(A, -35)], B);
        w.caps.keep_off = false;
        w.after(25.0, |w| w.ap(B).alive = false);
        let mut r = Rig::start(w, Rig::settings());
        r.until(&format!("now on {A}"), 90.0);
        r.w.borrow_mut().join(B); // the OS goes back to the strongest
        r.run_for(60.0);
        r.assert_on(A);
    }

    #[test]
    fn without_radio_names_it_still_diagnoses_reconnects_and_resets() {
        let mut w = world(&[], B);
        w.caps = Caps::link_health("hidden by the OS");
        w.on_reset = Some(|w| {
            all_alive(w);
            w.scan_refused = false;
        });
        w.after(25.0, |w| {
            all_dead(w);
            w.scan_refused = true;
        });
        let mut r = Rig::start(w, home_cfg());
        r.until("nothing else works: reconnecting", 90.0);
        r.until("after the driver reset: internet back", 90.0);
        assert!(r.e.db().entries().is_empty());
        r.assert_never("trying");
        r.assert_never("switching from");
        assert_eq!(r.count("hidden by the OS"), 1);
    }

    #[test]
    fn without_radio_names_a_card_that_goes_deaf_is_still_noticed() {
        let mut w = world(&[], B);
        w.caps = Caps::link_health("hidden by the OS");
        w.after(60.0, |w| w.aps.iter_mut().for_each(|a| (a.alive, a.on_air) = (false, a.bssid == B)));
        w.after(61.0, |w| w.deaf = true);
        let mut r = Rig::start(w, Rig::settings());
        r.until("a scan hears no radio at all (the last look heard 4)", 200.0);
        assert_eq!(r.w.borrow().resets, [1]);
    }

    #[test]
    fn a_stack_that_rejoins_by_itself_is_not_told_to_reconnect() {
        let mut w = world(&[], B);
        (w.caps.self_joins, w.caps.user_disconnect) = (true, false);
        w.after(20.0, |w| w.user_disconnected = true);
        let mut r = Rig::start(w, Rig::settings());
        r.run_for(600.0);
        assert_eq!(r.w.borrow().reconnects, 0);
        assert!(r.w.borrow().resets.is_empty());
    }
}

mod other_machines {
    use super::*;

    #[test]
    fn a_network_that_blocks_ping_is_not_blamed() {
        let mut w = world(&[], B);
        w.icmp_blocked = true;
        w.router_ignores = true;
        let mut r = Rig::start(w, Rig::settings());
        r.run_for(900.0);
        assert_eq!(r.count("answers TCP but not ping"), 1);
        assert_eq!(r.count("trouble"), 1);
        assert!(r.e.db().entries().is_empty());
    }

    #[test]
    fn a_kill_switch_vpn_is_not_blamed() {
        let mut w = world(&[], B);
        w.bound_blocked = true;
        let mut r = Rig::start(w, Rig::settings());
        r.run_for(900.0);
        assert_eq!(r.count("(a VPN?)"), 1);
        assert!(r.e.db().entries().is_empty());
        assert_eq!(r.w.borrow().reconnects, 0);
    }

    #[test]
    fn working_ethernet_does_not_hide_a_dead_radio() {
        let mut w = world(&[(A, -35)], B);
        w.ethernet_up = true;
        w.after(25.0, |w| w.ap(B).alive = false);
        let mut r = Rig::start(w, Rig::settings());
        r.until(&format!("now on {A}"), 90.0);
        r.assert_never("(a VPN?)");
    }

    #[test]
    fn a_deliberate_disconnect_is_respected() {
        let mut w = world(&[], B);
        w.after(20.0, |w| w.user_disconnected = true);
        let mut r = Rig::start(w, Rig::settings());
        r.run_for(600.0);
        assert_eq!(r.count("disconnected on purpose"), 1);
        assert_eq!(r.w.borrow().reconnects, 0);
    }

    #[test]
    fn a_clock_jump_counts_as_a_new_connection_and_blames_nobody() {
        let mut r = Rig::start(world(&[(A, -35)], B), Rig::settings());
        r.run_for(30.0);
        r.w.borrow_mut().after(1.0, |w| w.wall += 3 * 3600);
        r.run_for(60.0);
        assert_eq!(r.count("the connection counts as new"), 1);
        assert!(r.e.db().entries().is_empty());
        r.assert_on(B);
    }

    #[test]
    fn no_interface_yet_waits_quietly() {
        let mut w = world(&[], B);
        w.iface_present = false;
        w.after(900.0, |w| w.iface_present = true);
        let mut r = Rig::start(w, Rig::settings());
        r.run_for(890.0);
        assert_eq!(r.count("no Wi-Fi interface yet"), 1);
        assert!(r.w.borrow().resets.is_empty());
        r.run_for(60.0);
        assert!(r.w.borrow().on().is_some());
    }

    #[test]
    fn the_users_own_keep_off_list_is_left_as_it_is() {
        let own = [C, A].map(|b| netwatcher::types::Bssid::parse(b).unwrap()).to_vec();
        let mut w = world(&[(A, -20), (B, -45), (HOT, -30)], B);
        // HOT is a third radio of the network here, and it refuses the laptop.
        (w.ap(HOT).ssid, w.ap(HOT).deny) = (MAIN.into(), true);
        w.keep_off.insert(MAIN.into(), own.clone());
        let mut r = Rig::start(w, Rig::settings());
        r.until(&format!("radio {HOT} failed"), 90.0);
        r.run_for(30.0);
        assert!([HOT, A, C].iter().all(|b| r.kept_off(MAIN, b)), "log:\n{}", r.log());
        r.assert_never(&format!("trying {A}"));
        r.w.borrow_mut().ap(B).alive = false;
        r.until("nothing else works: reconnecting", 90.0);
        r.run_for(30.0);
        assert!(r.kept_off(MAIN, A) && r.kept_off(MAIN, C), "log:\n{}", r.log());
        r.assert_never(&format!("trying {A}"));
        r.e.stop();
        let mut left = r.w.borrow().keep_off[MAIN].clone();
        left.sort();
        assert_eq!(left, [own[1].clone(), own[0].clone()]);
    }

    #[test]
    fn stopping_clears_the_keep_off_lists() {
        let mut w = world(&[(A, -45)], A);
        w.ap(B).deny = true;
        let mut r = Rig::start(w, Rig::settings());
        r.until(&format!("radio {B} failed"), 90.0);
        r.run_for(12.0);
        assert!(r.kept_off(MAIN, B));
        r.e.stop();
        assert!(!r.kept_off(MAIN, B));
    }
}

/// Things that happen at any moment, also in the middle of a step: each scenario is run again and
/// again with the event a little later.
mod at_any_moment {
    use super::*;

    /// Event times from `from` to `to`, `step` s apart.
    fn times(from: f64, to: f64, step: f64) -> impl Iterator<Item = f64> {
        (0..=((to - from) / step) as u32).map(move |i| from + step * i as f64)
    }

    #[test]
    fn a_network_chosen_during_the_diagnosis_is_not_left_again() {
        for t in times(26.0, 90.0, 1.0) {
            let mut w = world(&[(A, -35)], B);
            w.ap(A).ssid = OTHER.into();
            w.after(25.0, |w| w.ap(B).alive = false);
            w.after(t, |w| {
                w.join(C);
                w.reconnects = 0;
            });
            let mut r = Rig::start(w, Rig::settings());
            r.run_for(200.0);
            r.assert_never(&format!("trying {A}"));
            assert_eq!(r.w.borrow().reconnects, 0, "at {t}; log:\n{}", r.log());
            r.assert_on(C);
        }
    }

    #[test]
    fn a_network_change_during_a_test_blames_no_radio() {
        let mut picked = State::memory();
        (picked.sp_net, picked.sp_win) = (Some(MAIN.into()), Some(B.into()));
        for (cfg, state) in
            [(Rig::settings(), State::memory()), (speed_cfg(), State::memory()), (speed_cfg(), picked)]
        {
            for t in times(8.0, 60.0, 0.5) {
                let mut w = world(&[(A, -45)], A);
                w.speeds = [(A.to_string(), (9_000, 9_000)), (B.to_string(), (5_000, 5_000))].into();
                w.ap(C).alive = false;
                w.after(t, |w| w.join(C));
                let mut r = Rig::start_with(w, cfg.clone(), FailedRadios::memory(), state.clone());
                r.run_for(100.0);
                assert_eq!((r.fails(A), r.fails(B)), (0, 0), "at {t}; log:\n{}", r.log());
            }
        }
    }

    #[test]
    fn a_deliberate_disconnect_is_never_undone() {
        let mut quick = Rig::settings();
        quick.notup = 20;
        for (cfg, refuse) in [(Rig::settings(), false), (home_cfg(), false), (quick, true)] {
            for t in times(26.0, 120.0, 1.0) {
                let mut w = world(&[(A, -35)], B);
                w.after(25.0, move |w| {
                    all_dead(w);
                    w.aps.iter_mut().for_each(|a| a.deny = refuse);
                });
                w.after(t, |w| w.user_disconnected = true);
                let mut r = Rig::start(w, cfg.clone());
                r.run_for(300.0);
                assert_eq!(r.w.borrow().overruled, 0, "at {t}; log:\n{}", r.log());
            }
        }
    }

    #[test]
    fn a_stop_blames_no_radio_and_keeps_the_speed_check_due() {
        let mut picked = State::memory();
        (picked.sp_net, picked.sp_win) = (Some(MAIN.into()), Some(B.into()));
        for (cfg, state) in
            [(Rig::settings(), State::memory()), (speed_cfg(), State::memory()), (speed_cfg(), picked)]
        {
            for t in times(5.0, 60.0, 0.5) {
                let mut w = world(&[(A, -45)], A);
                w.speeds = [(A.to_string(), (9_000, 9_000)), (B.to_string(), (5_000, 5_000))].into();
                w.after(t, |w| w.stopping = true);
                let mut r = Rig::start_with(w, cfg.clone(), FailedRadios::memory(), state.clone());
                r.run_to_stop();
                assert!(r.e.db().entries().is_empty(), "at {t}; log:\n{}", r.log());
                let st = r.e.state();
                assert_eq!(st.sp_net.is_some(), st.sp_win.is_some(), "at {t}; log:\n{}", r.log());
            }
        }
    }

    #[test]
    fn a_stop_never_resets_the_card() {
        for t in times(20.0, 120.0, 0.5) {
            let mut w = world(&[(A, -35)], B);
            w.after(18.0, all_dead);
            w.after(t, |w| w.stopping = true);
            let mut r = Rig::start(w, Rig::settings());
            r.run_to_stop();
            assert!(r.w.borrow().resets.is_empty(), "at {t}; log:\n{}", r.log());
        }
    }

    #[test]
    fn a_stop_during_a_name_switch_does_not_switch_back() {
        for t in times(10.0, 70.0, 0.5) {
            let mut w = world(&[(A, -50), (B, -50)], B);
            w.ap(C).alive = false;
            w.after(t, |w| w.stopping = true);
            let mut r = Rig::start(w, home_cfg());
            r.run_to_stop();
            assert!(t > 50.0 || r.count("left alone for 40 min") == 0, "at {t}; log:\n{}", r.log());
        }
    }

    #[test]
    fn a_network_outside_the_group_is_not_left_for_the_group() {
        for (alive, dead_from) in [(true, 1e9), (false, 1e9), (true, 8.0)] {
            for t in times(9.0, 80.0, 0.5) {
                let mut w = world(&[(A, -50), (B, -50), (HOT, -80)], B);
                w.ap(C).alive = alive;
                w.after(dead_from, |w| (w.ap(A).alive, w.ap(B).alive) = (false, false));
                w.after(t, |w| w.join(HOT));
                let mut r = Rig::start(w, home_cfg());
                r.run_for(150.0);
                assert_eq!(r.w.borrow().on(), Some(HOT), "at {t}; log:\n{}", r.log());
            }
        }
    }

    #[test]
    fn a_radio_the_os_just_moved_to_is_not_blamed_for_the_last_one() {
        for t in times(25.0, 100.0, 0.25) {
            let mut w = world(&[], B);
            w.after(20.0, |w| w.half_loss = true);
            w.after(t, |w| {
                w.half_loss = false;
                w.join(A);
            });
            let mut r = Rig::start(w, Rig::settings());
            r.run_for(150.0);
            assert_eq!(r.fails(A), 0, "at {t}; log:\n{}", r.log());
            r.assert_on(A);
        }
    }

    #[test]
    fn a_link_that_blinks_does_not_start_a_speed_check_of_nothing() {
        let mut state = State::memory();
        (state.sp_net, state.sp_win) = (Some(MAIN.into()), Some(B.into()));
        for t in times(9.0, 13.0, 0.005) {
            let mut w = world(&[], B);
            w.after(t, |w| w.ap(B).deny = true);
            w.after(t + 0.3, |w| w.ap(B).deny = false);
            let mut r = Rig::start_with(w, speed_cfg(), FailedRadios::memory(), state.clone());
            r.run_for(60.0);
            r.assert_never("speed check of");
        }
    }

    #[test]
    fn a_byte_counter_that_blinks_is_not_a_full_line() {
        for t in times(25.0, 100.0, 1.0) {
            let mut w = world(&[(A, -35)], B);
            w.tx = 5e9;
            w.after(20.0, |w| w.half_loss = true);
            w.after(t, |w| w.tx_hidden = true);
            w.after(t + 4.0, |w| w.tx_hidden = false);
            let mut r = Rig::start(w, Rig::settings());
            r.run_for(150.0);
            r.assert_never("a full line");
        }
    }

    #[test]
    fn a_fastest_radio_out_of_reach_is_not_the_pick() {
        let mut seen = 0;
        for t in times(15.0, 60.0, 0.5) {
            let mut w = world(&[(A, -35)], B);
            w.speeds = [(A.to_string(), (5_000, 5_000)), (B.to_string(), (9_000, 9_000))].into();
            w.after(t, |w| (w.ap(A).deny, w.ap(B).deny) = (true, true));
            let mut r = Rig::start(w, speed_cfg());
            r.run_for(80.0);
            if r.count("could not get back to") == 1 {
                seen += 1;
                assert_eq!(r.e.state().sp_win, None, "at {t}; log:\n{}", r.log());
            }
        }
        assert!(seen > 0);
    }
}

mod left_waiting {
    use super::*;

    /// A world whose radio in use is taken for a full line at about 70 s.
    fn full_line() -> World {
        let mut w = world(&[(A, -35)], B);
        w.tx_rate = 200_000.0;
        w.after(20.0, |w| w.half_loss = true);
        w
    }

    #[test]
    fn a_pause_on_one_network_does_not_cover_the_next() {
        let mut r = Rig::start(full_line(), Rig::settings());
        r.until("a full line, not the radio", 200.0);
        {
            let mut w = r.w.borrow_mut();
            (w.tx_rate, w.half_loss) = (0.0, false);
            w.ap(C).alive = false;
            w.join(C);
        }
        r.until(&format!("trouble (dead) on '{OTHER}'"), 60.0);
    }

    #[test]
    fn a_pause_does_not_outlast_a_sleep_of_the_machine() {
        let mut r = Rig::start(full_line(), Rig::settings());
        r.until("a full line, not the radio", 200.0);
        {
            let mut w = r.w.borrow_mut();
            (w.tx_rate, w.half_loss) = (0.0, false);
            w.after(1.0, |w| {
                w.wall += 3 * 3600;
                w.ap(B).alive = false;
            });
        }
        r.until(&format!("now on {A}"), 90.0);
    }

    #[test]
    fn time_not_connected_before_a_sleep_does_not_count_after_it() {
        let mut w = world(&[], B);
        w.after(20.0, |w| w.aps.iter_mut().for_each(|a| a.deny = true));
        w.after(105.0, |w| w.wall += 3 * 3600);
        w.after(125.0, |w| w.aps.iter_mut().for_each(|a| a.deny = false));
        let mut r = Rig::start(w, Rig::settings());
        r.run_for(200.0);
        assert_eq!(r.count("the connection counts as new"), 1);
        r.assert_never("not connected for");
    }

    #[test]
    fn an_outage_before_a_sleep_does_not_switch_names_after_it() {
        let mut cfg = home_cfg();
        (cfg.home_down, cfg.home_every) = (60.0, 1e6);
        let mut w = world(&[], B);
        w.after(30.0, |w| w.ap(B).alive = false);
        w.after(30.0, |w| w.ap(A).alive = false);
        // A monotonic clock that counts the sleep (Windows).
        w.after(36.5, |w| {
            w.wall += 10_000;
            w.mono += 10_000.0;
            w.after(20.0, all_alive);
        });
        let mut r = Rig::start(w, cfg);
        while r.w.borrow().mono < 10_100.0 {
            r.e.tick();
        }
        assert_eq!(r.count("the connection counts as new"), 1, "log:\n{}", r.log());
        r.assert_never("switching from");
    }

    #[test]
    fn a_weak_radio_is_left_even_when_the_speed_check_can_never_run() {
        let mut w = world(&[(A, -80), (B, -50)], A);
        w.speeds = [(A.to_string(), (9_000, 9_000)), (B.to_string(), (5_000, 5_000))].into();
        (w.icmp_blocked, w.https_ok) = (true, false);
        let mut r = Rig::start(w, speed_cfg());
        r.run_for(1500.0);
        r.assert_on(B);
        assert!(r.w.borrow().tested.is_empty());
        r.w.borrow_mut().https_ok = true;
        r.until(&format!("speed check of '{MAIN}': using"), 120.0);
    }

    #[test]
    fn without_radio_names_it_does_not_scan_all_the_time() {
        let mut w = world(&[], B);
        w.caps = Caps::link_health("hidden by the OS");
        let mut r = Rig::start(w, Rig::settings());
        let before = r.w.borrow().scans;
        r.run_for(3600.0);
        let scans = r.w.borrow().scans - before;
        assert!(scans <= 7, "{scans} scans in an hour on a good link");
    }

    #[test]
    fn a_flaky_radio_is_gone_back_to_when_the_others_are_dead() {
        let mut w = world(&[(A, -35)], B);
        w.ap(A).alive = false;
        w.after(20.0, |w| w.half_loss = true);
        let mut r = Rig::start(w, Rig::settings());
        r.until(&format!("radio {A} failed"), 200.0);
        r.run_for(20.0);
        r.assert_on(B);
    }

    #[test]
    fn a_card_lost_before_the_first_connection_is_reset() {
        let mut w = world(&[], B);
        w.aps.iter_mut().for_each(|a| a.deny = true);
        w.on_reset = Some(|w| w.iface_present = true);
        w.advance(1.0);
        w.after(10.0, |w| w.iface_present = false);
        let mut cfg = Rig::settings();
        cfg.notup = 20;
        let mut r = Rig::start(w, cfg);
        r.run_for(200.0);
        assert!(!r.w.borrow().resets.is_empty(), "log:\n{}", r.log());
    }

    #[test]
    fn a_network_first_joined_after_a_reset_gets_its_speed_check() {
        let mut w = world(&[(B, -35)], A);
        w.speeds = [(A.to_string(), (5_000, 5_000)), (B.to_string(), (9_000, 9_000))].into();
        w.aps.iter_mut().for_each(|a| a.deny = true);
        w.on_reset = Some(|w| w.aps.iter_mut().for_each(|a| a.deny = false));
        w.kernel.push((30.0, "lab-card: firmware failed".into()));
        w.advance(1.0);
        let mut cfg = speed_cfg();
        cfg.notup = 20;
        let mut r = Rig::start(w, cfg);
        r.until("after the driver reset: internet back", 150.0);
        r.until(&format!("speed check of '{MAIN}': using {B}"), 120.0);
    }

    #[test]
    fn a_broken_ethernet_is_not_blamed_on_the_wifi_after_a_vpn() {
        let mut w = world(&[], B);
        w.bound_blocked = true;
        w.router_ignores = true;
        w.after(200.0, |w| (w.bound_blocked, w.ethernet_up, w.ethernet_dead) = (false, true, true));
        let mut r = Rig::start(w, Rig::settings());
        r.run_for(600.0);
        assert_eq!(r.count("(a VPN?)"), 1);
        assert!(r.e.db().entries().is_empty(), "log:\n{}", r.log());
    }

    #[test]
    fn without_a_keep_off_list_it_leaves_a_left_alone_radio_at_most_3_times() {
        let mut w = world(&[(A, -35)], B);
        w.caps.keep_off = false;
        let mut db = FailedRadios::memory();
        db.fail(B, "drops", w.wall);
        let mut r = Rig::start_with(w, Rig::settings(), db, State::memory());
        for _ in 0..3 {
            r.run_for(40.0);
            r.assert_on(A);
            r.w.borrow_mut().join(B); // the OS goes back to the strongest, which still works a little
        }
        r.run_for(60.0);
        r.assert_on(B);
    }
}

/// Writes docs/sample-log.txt from a real run: `TZ=UTC cargo test sample_log -- --ignored`.
#[test]
#[ignore = "rewrites docs/sample-log.txt"]
fn sample_log() {
    let mut w = world(&[(A, -58), (B, -50)], B);
    w.speeds = [(A.to_string(), (300_000, 5_000)), (B.to_string(), (900_000, 60_000))].into_iter().collect();
    w.on_reset = Some(all_alive);
    w.after(420.0, |w| w.ap(B).alive = false);
    w.after(480.0, |w| w.ap(B).alive = true);
    w.after(1500.0, |w| w.upstream = false);
    w.after(1620.0, |w| w.upstream = true);
    w.after(2400.0, |w| (w.tx_rate, w.half_loss) = (200_000.0, true));
    w.after(2500.0, |w| (w.tx_rate, w.half_loss) = (0.0, false));
    w.after(3600.0, |w| {
        all_dead(w);
        let t = w.mono;
        w.kernel.push((t + 10.0, "lab-card: firmware failed".into()));
    });
    let mut r = Rig::start(w, speed_cfg());
    r.run_for(4600.0);
    r.e.stop();
    std::fs::write("docs/sample-log.txt", r.log() + "\n").unwrap();
}
