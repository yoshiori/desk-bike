//! The recording loop: find the sensors, stay subscribed, write sessions and
//! the live status.
//!
//! The cadence sensor and the heart rate armband are followed by two tasks
//! that share one Bluetooth scan. The armband is optional: without it,
//! sessions are saved without heart rate.
//!
//! The sensor sleeps (stops advertising) when the crank is still, so this
//! keeps scanning until it shows up again. All decisions about sessions live
//! in SessionTracker; this module only moves bytes and handles BLE failures.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use btleplug::api::bleuuid::uuid_from_u16;
use btleplug::api::{Central, CentralEvent, Manager as _, Peripheral as _, PeripheralProperties, ScanFilter};
use btleplug::platform::{Adapter, Manager, Peripheral, PeripheralId};
use chrono::{Local, NaiveDate};
use futures::StreamExt;
use log::{debug, info, warn};
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::{interval, sleep, timeout};
use uuid::Uuid;

use crate::config::Config;
use crate::csc::{CrankReading, parse_battery_level, parse_measurement};
use crate::hrm::parse_heart_rate;
use crate::live::live_status;
use crate::session::{Session, SessionTracker, Time};
use crate::store::{append_session, load_last_reading, read_sessions, save_last_reading, write_atomically};

const CSC_SERVICE_UUID: Uuid = uuid_from_u16(0x1816);
const CSC_MEASUREMENT_UUID: Uuid = uuid_from_u16(0x2A5B);
const BATTERY_LEVEL_UUID: Uuid = uuid_from_u16(0x2A19);
const HEART_RATE_MEASUREMENT_UUID: Uuid = uuid_from_u16(0x2A37);

const SCAN_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// Also the bar's refresh rate.
const TICK: Duration = Duration::from_secs(1);
/// Notifications stop silently when the link drops, so check it this often.
const LINK_CHECK: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_secs(5);
/// Disconnecting on shutdown must not hold up systemd's stop.
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Reading the services again on the same connection is cheaper than reconnecting.
const SERVICE_DISCOVERY_ATTEMPTS: u32 = 4;

pub struct Paths {
    pub sessions: PathBuf,
    pub sensor_state: PathBuf,
    pub status: PathBuf,
}

fn now() -> Time {
    Local::now().fixed_offset()
}

/// Everything the BLE task and the ticker share.
struct Recorder {
    tracker: SessionTracker,
    paths: Paths,
    today: Option<NaiveDate>,
    saved_today_seconds: f64,
    saved_reading: Option<CrankReading>,
}

impl Recorder {
    fn new(paths: Paths, easy_heart_rate_max: u16) -> Self {
        // The sensor's counters from the last run let the first connection
        // count revolutions made while the sensor was waking up and connecting.
        let last = load_last_reading(&paths.sensor_state);
        let tracker = SessionTracker::new(last).with_easy_heart_rate_max(easy_heart_rate_max);
        Recorder { tracker, paths, today: None, saved_today_seconds: 0.0, saved_reading: last }
    }

    fn save(&mut self, session: Session) {
        match append_session(&self.paths.sessions, &session) {
            Ok(()) => info!(
                "saved session {}: {:.0} s, {} revs, {:.0} rpm, heart rate {}",
                session.start.format("%Y-%m-%dT%H:%M:%S%:z"),
                session.moving_seconds,
                session.revolutions,
                session.average_cadence(),
                session.average_heart_rate().map_or("none".to_string(), |bpm| format!("{bpm:.0} bpm"))
            ),
            Err(e) => warn!("could not append the session to {}: {e}. It is lost.", self.paths.sessions.display()),
        }
        if Some(session.start.with_timezone(&Local).date_naive()) == self.today {
            self.saved_today_seconds += session.moving_seconds;
        }
    }

    fn saved_today_seconds(&mut self, now: Time) -> f64 {
        let day = now.date_naive();
        if self.today != Some(day) {
            self.today = Some(day);
            self.saved_today_seconds = match read_sessions(&self.paths.sessions) {
                Ok(sessions) => sessions
                    .iter()
                    .filter(|s| s.start.with_timezone(now.offset()).date_naive() == day)
                    .map(|s| s.moving_seconds)
                    .sum(),
                Err(e) => {
                    warn!("could not read {}: {e}. Today's total on the bar starts from 0.", self.paths.sessions.display());
                    0.0
                }
            };
        }
        self.saved_today_seconds
    }

    fn tick(&mut self) {
        let now = now();
        if let Some(session) = self.tracker.tick(now) {
            self.save(session);
        }
        if let Some(yesterday) = self.tracker.split_day(now) {
            self.save(yesterday);
        }
        let saved_today = self.saved_today_seconds(now);
        let status = live_status(&self.tracker, now, saved_today);
        let json = serde_json::to_string(&status).expect("LiveStatus serializes");
        if let Err(e) = write_atomically(&self.paths.status, &json) {
            warn!("could not write the live status to {}: {e}. The eww bar will not update.", self.paths.status.display());
        }
        // Saving while connected, not only on disconnect, keeps the counters
        // when the process is killed or the PC loses power.
        if self.tracker.last_reading != self.saved_reading {
            self.remember_counters();
        }
    }

    fn remember_counters(&mut self) {
        let Some(reading) = self.tracker.last_reading else { return };
        match save_last_reading(&self.paths.sensor_state, &reading) {
            Ok(()) => self.saved_reading = Some(reading),
            Err(e) => warn!(
                "could not save the sensor counters to {}: {e}. Revolutions made before the next connection will not be counted.",
                self.paths.sensor_state.display()
            ),
        }
    }

    fn shutdown(&mut self) {
        if let Some(session) = self.tracker.close() {
            self.save(session);
        }
        self.remember_counters();
        // A missing file hides the bar segment.
        let _ = std::fs::remove_file(&self.paths.status);
    }
}

type Shared = Arc<Mutex<Recorder>>;

/// Starting and stopping the Bluetooth scan; a trait so Scans can be tested
/// without BlueZ.
trait Scanner {
    async fn start(&self) -> Result<()>;
    async fn stop(&self);
}

impl Scanner for Adapter {
    async fn start(&self) -> Result<()> {
        self.start_scan(ScanFilter::default()).await.context("cannot start a Bluetooth scan")
    }

    async fn stop(&self) {
        let _ = self.stop_scan().await;
    }
}

/// BlueZ has one discovery per client: the first task that looks for a sensor
/// starts the scan and the last one to finish stops it, so neither stops the
/// other's search.
#[derive(Default)]
struct Scans {
    searching: tokio::sync::Mutex<usize>,
    /// BlueZ answers "In Progress" to a second connection attempt while one is
    /// running, so the sensor and the armband connect one at a time.
    connecting: tokio::sync::Mutex<()>,
}

impl Scans {
    /// The sensor and the armband search in turns that overlap, so the count
    /// rarely drops to 0. A search that joins another restarts the scan, so a
    /// scan BlueZ ended on its own does not stay off for good (on 2026-12-18
    /// nothing was found for 14 hours until a restart).
    async fn start(&self, scanner: &impl Scanner) -> Result<()> {
        let mut searching = self.searching.lock().await;
        if *searching > 0 {
            scanner.stop().await;
        }
        scanner.start().await?;
        *searching += 1;
        Ok(())
    }

    async fn stop(&self, scanner: &impl Scanner) {
        let mut searching = self.searching.lock().await;
        *searching = searching.saturating_sub(1);
        if *searching == 0 {
            scanner.stop().await;
        }
    }
}

fn lock(shared: &Shared) -> std::sync::MutexGuard<'_, Recorder> {
    shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub async fn run(config: Config, paths: Paths) -> Result<()> {
    let shared: Shared = Arc::new(Mutex::new(Recorder::new(paths, config.easy_heart_rate_max)));
    let manager = Manager::new().await.context("cannot reach BlueZ over D-Bus; is bluetoothd running?")?;
    let adapter = manager
        .adapters()
        .await?
        .into_iter()
        .next()
        .context("no Bluetooth adapter found; check `bluetoothctl show`")?;

    let ticker = {
        let shared = shared.clone();
        tokio::spawn(async move {
            let mut every = interval(TICK);
            loop {
                every.tick().await;
                lock(&shared).tick();
            }
        })
    };

    info!(
        "waiting for a sensor named {}* (spin the crank to wake it) and an armband named {}*",
        config.sensor_name_prefix, config.heart_rate_sensor_name_prefix
    );
    let scans = Scans::default();
    let mut terminate = signal(SignalKind::terminate()).context("cannot listen for SIGTERM")?;
    let result = tokio::select! {
        result = async {
            tokio::try_join!(
                record_forever(&adapter, &config, &shared, &scans),
                record_heart_rate_forever(&adapter, &config, &shared, &scans),
            )
            .map(|_| ())
        } => result,
        _ = tokio::signal::ctrl_c() => Ok(()),
        _ = terminate.recv() => Ok(()),
    };
    ticker.abort();
    lock(&shared).shutdown();
    disconnect_ours(&adapter, &config).await;
    info!("stopped");
    result
}

fn is_cadence_sensor(props: &PeripheralProperties, config: &Config) -> bool {
    has_name_prefix(props, &config.sensor_name_prefix) || props.services.contains(&CSC_SERVICE_UUID)
}

fn is_armband(props: &PeripheralProperties, config: &Config) -> bool {
    has_name_prefix(props, &config.heart_rate_sensor_name_prefix)
}

/// BlueZ keeps a link after the process that made it exits, and a connected
/// sensor stops advertising, so the next run could never find it (on
/// 2026-12-16 the bar stayed empty for minutes after a restart). Dropping the
/// links on the way out avoids that; find_sensor also picks up any left over.
async fn disconnect_ours(adapter: &Adapter, config: &Config) {
    let Ok(peripherals) = adapter.peripherals().await else { return };
    for peripheral in peripherals {
        if !peripheral.is_connected().await.unwrap_or(false) {
            continue;
        }
        let Ok(Some(props)) = peripheral.properties().await else { continue };
        if is_cadence_sensor(&props, config) || is_armband(&props, config) {
            let _ = timeout(DISCONNECT_TIMEOUT, peripheral.disconnect()).await;
        }
    }
}

async fn record_forever(adapter: &Adapter, config: &Config, shared: &Shared, scans: &Scans) -> Result<()> {
    let wanted = |props: &PeripheralProperties| is_cadence_sensor(props, config);
    loop {
        let Some(sensor) = find_sensor(adapter, scans, "the sensor", wanted).await? else { continue };
        match stream_readings(&sensor, shared, scans).await {
            Ok(()) => info!("disconnected from {}", sensor.address()),
            Err(e) => {
                warn!(
                    "sensor {} failed: {e:#}. Retrying in {} s; if it keeps failing, check that no phone or bike computer is connected to it.",
                    sensor.address(),
                    RETRY_DELAY.as_secs()
                );
                sleep(RETRY_DELAY).await;
            }
        }
        let _ = sensor.disconnect().await;
        let mut recorder = lock(shared);
        recorder.tracker.reset_baseline();
        recorder.remember_counters();
    }
}

/// Follows the armband while it is worn; it only adds heart rate to sessions.
async fn record_heart_rate_forever(adapter: &Adapter, config: &Config, shared: &Shared, scans: &Scans) -> Result<()> {
    let wanted = |props: &PeripheralProperties| is_armband(props, config);
    loop {
        let Some(armband) = find_sensor(adapter, scans, "the armband", wanted).await? else { continue };
        match stream_heart_rate(&armband, shared, scans).await {
            Ok(()) => info!("disconnected from the armband {}", armband.address()),
            Err(e) => {
                warn!(
                    "armband {} failed: {e:#}. Retrying in {} s; sessions are saved without heart rate meanwhile.",
                    armband.address(),
                    RETRY_DELAY.as_secs()
                );
                sleep(RETRY_DELAY).await;
            }
        }
        let _ = armband.disconnect().await;
    }
}

fn has_name_prefix(props: &PeripheralProperties, prefix: &str) -> bool {
    props.local_name.as_deref().is_some_and(|n| n.starts_with(prefix))
}

/// A wanted device that is advertising now or already connected. BlueZ
/// remembers devices it saw before; RSSI is only set for ones advertising
/// right now.
fn usable(props: &PeripheralProperties, connected: bool, wanted: impl Fn(&PeripheralProperties) -> bool) -> bool {
    (connected || props.rssi.is_some()) && wanted(props)
}

/// A wanted device already connected in BlueZ (left by an earlier run).
async fn already_connected(adapter: &Adapter, wanted: &impl Fn(&PeripheralProperties) -> bool) -> Option<Peripheral> {
    for peripheral in adapter.peripherals().await.ok()? {
        if !peripheral.is_connected().await.unwrap_or(false) {
            continue;
        }
        let Ok(Some(props)) = peripheral.properties().await else { continue };
        if usable(&props, true, wanted) {
            info!("{} is already connected; using that link", peripheral.address());
            return Some(peripheral);
        }
    }
    None
}

/// The device an event shows advertising. BlueZ announces a device once and
/// keeps it, so when a known sensor wakes up again, btleplug 0.12+ reports only
/// its RSSI changing (RssiUpdate); 0.11 sent DeviceUpdated for that.
fn advertising_device(event: CentralEvent) -> Option<PeripheralId> {
    match event {
        CentralEvent::DeviceDiscovered(id) | CentralEvent::DeviceUpdated(id) | CentralEvent::RssiUpdate { id, .. } => {
            Some(id)
        }
        _ => None,
    }
}

/// The first advertising device that `wanted` accepts, or None when nothing
/// showed up in time.
async fn find_sensor(
    adapter: &Adapter,
    scans: &Scans,
    what: &str,
    wanted: impl Fn(&PeripheralProperties) -> bool,
) -> Result<Option<Peripheral>> {
    if let Some(peripheral) = already_connected(adapter, &wanted).await {
        return Ok(Some(peripheral));
    }
    let mut events = adapter.events().await.context("cannot watch Bluetooth events")?;
    scans.start(adapter).await?;
    let found = timeout(SCAN_TIMEOUT, async {
        while let Some(event) = events.next().await {
            let Some(id) = advertising_device(event) else { continue };
            let Ok(peripheral) = adapter.peripheral(&id).await else { continue };
            let Ok(Some(props)) = peripheral.properties().await else { continue };
            if usable(&props, false, &wanted) {
                return Some(peripheral);
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    scans.stop(adapter).await;
    if found.is_none() {
        // Debug, as it repeats every 30 s while the bike is still. With
        // RUST_LOG=desk_bike=debug it shows whether the search still runs.
        debug!("{what} did not show up in {} s; searching again", SCAN_TIMEOUT.as_secs());
    }
    Ok(found)
}

/// `connect` already waited for BlueZ to resolve the services: bluez-async
/// waits up to 30 s, cut short by CONNECT_TIMEOUT, after which btleplug drops the
/// half-made link. If reading them still fails while the link is up, trying
/// again on the same connection is much faster than disconnecting, rescanning and
/// reconnecting (the bar showed nothing for most of a minute on 2026-11-17).
async fn discover_services(sensor: &Peripheral) -> Result<()> {
    let mut attempt = 1;
    loop {
        match sensor.discover_services().await {
            Ok(()) => return Ok(()),
            Err(e) if attempt < SERVICE_DISCOVERY_ATTEMPTS && sensor.is_connected().await.unwrap_or(false) => {
                info!("service discovery attempt {attempt} failed ({e}); waiting again on the same connection");
                attempt += 1;
            }
            Err(e) => return Err(e).context("cannot read the sensor's services"),
        }
    }
}

/// Connects and reads the services, one device at a time.
async fn connect(device: &Peripheral, scans: &Scans) -> Result<()> {
    let _one_at_a_time = scans.connecting.lock().await;
    if !device.is_connected().await.unwrap_or(false) {
        timeout(CONNECT_TIMEOUT, device.connect()).await.context("timed out connecting")??;
    }
    discover_services(device).await
}

/// The sensor's battery level, read once per connection. Missing or failing is
/// only logged: recording works without it.
async fn read_battery(sensor: &Peripheral) -> Option<u8> {
    let Some(level) = sensor.characteristics().into_iter().find(|c| c.uuid == BATTERY_LEVEL_UUID) else {
        info!("the sensor has no battery level characteristic; sessions are saved without it");
        return None;
    };
    match sensor.read(&level).await {
        Ok(data) => parse_battery_level(&data).or_else(|| {
            warn!("the sensor sent an invalid battery level {data:?}; ignoring it");
            None
        }),
        Err(e) => {
            warn!("could not read the sensor's battery level: {e}. The next connection tries again.");
            None
        }
    }
}

/// Feeds notifications to the tracker until the link drops.
async fn stream_readings(sensor: &Peripheral, shared: &Shared, scans: &Scans) -> Result<()> {
    connect(sensor, scans).await?;
    let measurement = sensor
        .characteristics()
        .into_iter()
        .find(|c| c.uuid == CSC_MEASUREMENT_UUID)
        .context("the sensor has no CSC measurement; is it a cadence sensor?")?;
    let notifications = sensor.notifications().await?;
    sensor.subscribe(&measurement).await.context("cannot subscribe to cadence notifications")?;
    let name = sensor.properties().await.ok().flatten().and_then(|p| p.local_name).unwrap_or_default();
    info!("connected to {name} ({})", sensor.address());
    if let Some(percent) = read_battery(sensor).await {
        info!("sensor battery {percent}%");
        lock(shared).tracker.set_battery(percent);
    }

    follow(sensor, CSC_MEASUREMENT_UUID, notifications, |value| {
        if let Some(reading) = parse_measurement(value) {
            lock(shared).tracker.feed(now(), reading);
        }
    })
    .await
}

/// Feeds the armband's heart rate to the tracker until the link drops.
async fn stream_heart_rate(armband: &Peripheral, shared: &Shared, scans: &Scans) -> Result<()> {
    connect(armband, scans).await?;
    let measurement = armband
        .characteristics()
        .into_iter()
        .find(|c| c.uuid == HEART_RATE_MEASUREMENT_UUID)
        .context("the armband has no heart rate measurement; is it a heart rate monitor?")?;
    let notifications = armband.notifications().await?;
    armband.subscribe(&measurement).await.context("cannot subscribe to heart rate notifications")?;
    let name = armband.properties().await.ok().flatten().and_then(|p| p.local_name).unwrap_or_default();
    info!("connected to the armband {name} ({})", armband.address());
    follow(armband, HEART_RATE_MEASUREMENT_UUID, notifications, |value| {
        if let Some(bpm) = parse_heart_rate(value) {
            lock(shared).tracker.feed_heart_rate(now(), bpm);
        }
    })
    .await
}

/// Passes each notification of `uuid` to `on_value` until the link drops.
/// Notifications stop silently when the link drops, so the link is checked too.
async fn follow(
    device: &Peripheral,
    uuid: Uuid,
    mut notifications: impl futures::Stream<Item = btleplug::api::ValueNotification> + Unpin,
    mut on_value: impl FnMut(&[u8]),
) -> Result<()> {
    let mut link_check = interval(LINK_CHECK);
    loop {
        tokio::select! {
            notification = notifications.next() => match notification {
                Some(n) if n.uuid == uuid => on_value(&n.value),
                Some(_) => {}
                None => return Ok(()),
            },
            _ = link_check.tick() => {
                if !device.is_connected().await.unwrap_or(false) {
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peripheral_id(address: &str) -> PeripheralId {
        let path = format!("/org/bluez/hci0/dev_{}", address.replace(':', "_"));
        serde_json::from_value(serde_json::json!({ "object_path": path })).unwrap()
    }

    #[test]
    fn an_rssi_update_means_the_device_is_advertising() {
        // btleplug 0.12+ reports a known device that starts advertising again
        // only through RssiUpdate; 0.11 sent DeviceUpdated.
        let id = peripheral_id("E9:1E:74:45:7D:DD");
        let event = CentralEvent::RssiUpdate { id: id.clone(), rssi: -67 };
        assert_eq!(advertising_device(event), Some(id));
    }

    #[test]
    fn discovered_and_updated_devices_are_advertising() {
        let id = peripheral_id("E9:1E:74:45:7D:DD");
        assert_eq!(advertising_device(CentralEvent::DeviceDiscovered(id.clone())), Some(id.clone()));
        assert_eq!(advertising_device(CentralEvent::DeviceUpdated(id.clone())), Some(id));
    }

    #[test]
    fn other_events_are_not_advertising() {
        let id = peripheral_id("E9:1E:74:45:7D:DD");
        assert_eq!(advertising_device(CentralEvent::DeviceDisconnected(id)), None);
    }

    fn props(name: &str, rssi: Option<i16>) -> PeripheralProperties {
        PeripheralProperties { local_name: Some(name.into()), rssi, ..Default::default() }
    }

    fn cadence(props: &PeripheralProperties) -> bool {
        has_name_prefix(props, "CYCPLUS")
    }

    #[test]
    fn an_advertising_sensor_is_usable() {
        assert!(usable(&props("CYCPLUS C3", Some(-60)), false, cadence));
    }

    #[test]
    fn a_sensor_left_connected_is_usable_although_it_does_not_advertise() {
        // A restart leaves the link to the previous process in BlueZ, and a
        // connected sensor stops advertising.
        assert!(usable(&props("CYCPLUS C3", None), true, cadence));
    }

    #[test]
    fn a_remembered_sensor_that_is_away_is_not_usable() {
        assert!(!usable(&props("CYCPLUS C3", None), false, cadence));
    }

    #[test]
    fn other_devices_are_not_usable() {
        assert!(!usable(&props("HW9 16906", Some(-60)), true, cadence));
    }

    #[derive(Default)]
    struct FakeScanner {
        calls: Mutex<Vec<&'static str>>,
    }

    impl FakeScanner {
        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Scanner for FakeScanner {
        async fn start(&self) -> Result<()> {
            self.calls.lock().unwrap().push("start");
            Ok(())
        }

        async fn stop(&self) {
            self.calls.lock().unwrap().push("stop");
        }
    }

    #[tokio::test]
    async fn the_first_search_starts_the_scan() {
        let (scans, scanner) = (Scans::default(), FakeScanner::default());
        scans.start(&scanner).await.unwrap();
        assert_eq!(scanner.calls(), ["start"]);
    }

    #[tokio::test]
    async fn a_search_that_overlaps_another_restarts_the_scan() {
        // The sensor and the armband search in turns that overlap, so the
        // count never drops to 0; without a restart a scan that BlueZ ended
        // was never started again (2026-12-18).
        let (scans, scanner) = (Scans::default(), FakeScanner::default());
        scans.start(&scanner).await.unwrap();
        scans.start(&scanner).await.unwrap();
        assert_eq!(scanner.calls(), ["start", "stop", "start"]);
    }

    #[tokio::test]
    async fn the_scan_stops_only_when_the_last_search_ends() {
        let (scans, scanner) = (Scans::default(), FakeScanner::default());
        scans.start(&scanner).await.unwrap();
        scans.start(&scanner).await.unwrap();
        scans.stop(&scanner).await;
        assert_eq!(scanner.calls(), ["start", "stop", "start"]);
        scans.stop(&scanner).await;
        assert_eq!(scanner.calls(), ["start", "stop", "start", "stop"]);
    }
}
