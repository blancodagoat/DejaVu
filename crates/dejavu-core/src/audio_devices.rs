//! Extra output devices (1.5, #11): which ticked devices a segment records, how the
//! captured app's device is picked, and the settings list. Pure policy; the WASAPI
//! side lives in `dejavu-win::audio`. Stage 4's per-track devices build on these.

/// Endpoint IDs compare case-insensitively.
pub fn same_id(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn contains(list: &[String], id: &str) -> bool {
    list.iter().any(|x| same_id(x, id))
}

/// What the main stream of a segment hears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainHears {
    /// One endpoint captured whole: the default device, or the captured app's own
    /// routed device.
    Endpoint,
    /// Process loopback including the captured app's tree: that app on every device.
    AppOnEveryDevice,
    /// Process loopback excluding a tree (Discord): every device, minus that tree.
    EveryDeviceMinusExcluded,
}

impl MainHears {
    /// Process loopback hears every output device, not just the default one.
    pub fn every_device(self) -> bool {
        !matches!(self, MainHears::Endpoint)
    }
}

/// Which ticked devices a segment records, and why the others are not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtraPlan {
    /// Devices captured whole through their own loopback and mixed in drift-corrected.
    pub open: Vec<String>,
    /// Ticked devices the main stream already hears in full.
    pub heard_by_main: Vec<String>,
    /// Ticked devices left out because the excluded app (Discord) has audio sessions
    /// there: captured whole, they would carry it into the mix.
    pub kept_out: Vec<String>,
}

/// The default device and the main stream's own device are never mixed twice, nor is
/// a device listed twice. On the exclude route the main stream already hears every
/// device minus the excluded tree, so nothing is opened. Elsewhere a ticked device
/// that hosts any audio session of the excluded tree (`excluded_devices`; active or
/// idle, since an idle session can start playing mid-segment) is kept out: 2.0 never
/// puts Discord in the track-1 mix. 1.5 instead added Discord's own audio back when it
/// played on ticked devices alone.
pub fn plan_extras(
    ticked: &[String],
    default_id: Option<&str>,
    main_device_id: Option<&str>,
    main: MainHears,
    excluded_devices: &[String],
) -> ExtraPlan {
    let mut plan = ExtraPlan::default();
    let mut seen: Vec<String> = Vec::new();
    for id in ticked {
        if id.trim().is_empty() || contains(&seen, id) {
            continue;
        }
        seen.push(id.clone());
        if default_id.is_some_and(|d| same_id(d, id))
            || main_device_id.is_some_and(|d| same_id(d, id))
        {
            continue;
        }
        if main == MainHears::EveryDeviceMinusExcluded {
            plan.heard_by_main.push(id.clone());
        } else if contains(excluded_devices, id) {
            plan.kept_out.push(id.clone());
        } else {
            plan.open.push(id.clone());
        }
    }
    plan
}

/// Whether an extra stream for `device` must fall silent when `new_default` becomes the
/// default output: on routes that hear every device, a game following the default now
/// plays there and the main stream carries it too. An endpoint main stream stays on the
/// device it opened, so nothing is doubled there (1.5 `MuteOnDefaultChange`).
pub fn mute_on_default_change(device: &str, new_default: &str, main: MainHears) -> bool {
    main.every_device() && same_id(device, new_default)
}

/// One output device as the session search sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionSeen {
    /// The app has an audio session there.
    pub has: bool,
    /// One of those sessions is playing right now.
    pub active: bool,
    pub is_default: bool,
}

/// The device the captured app plays on (1.5 `41e5f04`). An app often keeps sessions on
/// several devices: a game plays on Sonar Gaming and keeps an idle session on Sonar
/// Chat. Taking the first device found picked Chat and recorded all of it, Discord
/// included. A device where the app is playing wins, the default among those (process
/// loopback can isolate the app there); only with nothing playing does an idle session
/// decide, again preferring the default.
pub fn pick_session_device(devices: &[SessionSeen]) -> Option<usize> {
    let best = |active: bool| {
        let mut slot: Option<usize> = None;
        for (i, d) in devices.iter().enumerate() {
            if !d.has || d.active != active {
                continue;
            }
            if slot.is_none_or(|s| d.is_default && !devices[s].is_default) {
                slot = Some(i);
            }
        }
        slot
    };
    best(true).or_else(|| best(false))
}

/// An active output device, as Windows lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// One row of the settings list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRow {
    pub id: String,
    pub name: String,
    /// Always recorded: shown on and not changeable.
    pub is_default: bool,
    pub ticked: bool,
    /// A ticked device that is not plugged in, kept so it can be unticked.
    pub disconnected: bool,
}

/// What the settings page shows: every active output (the default first, then in
/// Windows' order), then ticked devices that are not connected now, as 1.5's tray
/// submenu lists them.
pub fn device_rows(active: &[OutputDevice], ticked: &[String]) -> Vec<DeviceRow> {
    let mut rows: Vec<DeviceRow> = active
        .iter()
        .filter(|d| d.is_default)
        .chain(active.iter().filter(|d| !d.is_default))
        .map(|d| DeviceRow {
            id: d.id.clone(),
            name: d.name.clone(),
            is_default: d.is_default,
            ticked: d.is_default || contains(ticked, &d.id),
            disconnected: false,
        })
        .collect();
    for id in ticked {
        if !rows.iter().any(|r| same_id(&r.id, id)) {
            rows.push(DeviceRow {
                id: id.clone(),
                name: "Disconnected device".into(),
                is_default: false,
                ticked: true,
                disconnected: true,
            });
        }
    }
    rows
}

/// Ticks or unticks `id`. Unticking removes every spelling of it.
pub fn toggle_device(ticked: &[String], id: &str) -> Vec<String> {
    if contains(ticked, id) {
        ticked.iter().filter(|x| !same_id(x, id)).cloned().collect()
    } else {
        let mut out = ticked.to_vec();
        out.push(id.to_string());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn never_mixes_a_device_twice() {
        let p = plan_extras(
            &v(&["{chat}", "{GAME}", "{CHAT}", "", "{main}", "{wave}"]),
            Some("{game}"),
            Some("{main}"),
            MainHears::Endpoint,
            &[],
        );
        assert_eq!(p.open, v(&["{chat}", "{wave}"]));
        assert!(p.heard_by_main.is_empty() && p.kept_out.is_empty());
    }

    #[test]
    fn exclude_route_opens_nothing_and_never_adds_discord_back() {
        // Discord plays on Chat alone: 1.5 would add its audio back; 2.0 never does.
        let p = plan_extras(
            &v(&["{chat}", "{game}"]),
            Some("{game}"),
            Some("{game}"),
            MainHears::EveryDeviceMinusExcluded,
            &v(&["{chat}"]),
        );
        assert!(p.open.is_empty());
        assert_eq!(p.heard_by_main, v(&["{chat}"]));
        assert!(p.kept_out.is_empty());
    }

    #[test]
    fn a_device_holding_the_excluded_app_is_kept_out() {
        for main in [MainHears::Endpoint, MainHears::AppOnEveryDevice] {
            let p = plan_extras(
                &v(&["{chat}", "{wave}"]),
                Some("{game}"),
                None,
                main,
                &v(&["{CHAT}"]),
            );
            assert_eq!(p.open, v(&["{wave}"]), "{main:?}");
            assert_eq!(p.kept_out, v(&["{chat}"]), "{main:?}");
        }
    }

    #[test]
    fn default_change_mutes_only_where_main_hears_every_device() {
        assert!(mute_on_default_change(
            "{chat}",
            "{CHAT}",
            MainHears::AppOnEveryDevice
        ));
        assert!(!mute_on_default_change(
            "{chat}",
            "{chat}",
            MainHears::Endpoint
        ));
        assert!(!mute_on_default_change(
            "{chat}",
            "{game}",
            MainHears::AppOnEveryDevice
        ));
    }

    fn s(has: bool, active: bool, is_default: bool) -> SessionSeen {
        SessionSeen {
            has,
            active,
            is_default,
        }
    }

    #[test]
    fn the_device_the_app_plays_on_wins() {
        // The 1.5.2 leak: idle on Chat (listed first), playing on Gaming (default).
        assert_eq!(
            pick_session_device(&[s(true, false, false), s(true, true, true)]),
            Some(1)
        );
        // Playing on a routed device beats idle on the default.
        assert_eq!(
            pick_session_device(&[s(true, false, true), s(true, true, false)]),
            Some(1)
        );
        // Playing on two: the default.
        assert_eq!(
            pick_session_device(&[s(true, true, false), s(true, true, true)]),
            Some(1)
        );
        // Idle only: the default, else the first.
        assert_eq!(
            pick_session_device(&[s(true, false, false), s(true, false, true)]),
            Some(1)
        );
        assert_eq!(
            pick_session_device(&[
                s(false, false, true),
                s(true, false, false),
                s(true, false, false)
            ]),
            Some(1)
        );
        assert_eq!(pick_session_device(&[s(false, false, true)]), None);
        assert_eq!(pick_session_device(&[]), None);
    }

    #[test]
    fn rows_list_the_default_first_and_keep_disconnected_ticks() {
        let active = vec![
            OutputDevice {
                id: "{chat}".into(),
                name: "Chat".into(),
                is_default: false,
            },
            OutputDevice {
                id: "{game}".into(),
                name: "Gaming".into(),
                is_default: true,
            },
        ];
        let rows = device_rows(&active, &v(&["{CHAT}", "{gone}"]));
        let got: Vec<_> = rows
            .iter()
            .map(|r| (r.name.as_str(), r.is_default, r.ticked, r.disconnected))
            .collect();
        assert_eq!(
            got,
            [
                ("Gaming", true, true, false),
                ("Chat", false, true, false),
                ("Disconnected device", false, true, true),
            ]
        );
        assert_eq!(rows[2].id, "{gone}");
    }

    #[test]
    fn toggling_adds_and_removes_every_spelling() {
        assert_eq!(toggle_device(&v(&["{a}"]), "{b}"), v(&["{a}", "{b}"]));
        assert_eq!(toggle_device(&v(&["{a}", "{B}"]), "{b}"), v(&["{a}"]));
    }
}
