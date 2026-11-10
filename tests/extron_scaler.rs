#![forbid(unsafe_code)]

mod hardware {
    mod automatic {
        use crossbeam_channel::{Receiver, bounded};
        use std::time::{Duration, Instant};
        use waykvmviewer::device::Device;
        use waykvmviewer::hardware::{ScalerMonitorState, ScalerSample, ThreadedScalerMonitor};
        use waykvmviewer::{
            discovery::discover,
            hardware::{ExtronScaler, ScalerBackend, scaler::ScalerError},
        };

        fn scaler_device() -> Device {
            let _ = env_logger::builder()
                .is_test(true)
                .filter_level(log::LevelFilter::Debug)
                .try_init();
            let devices = discover().expect("Cannot enumerate Extron control ports");
            let candidates = ExtronScaler::find(&devices);
            let [device] = candidates.as_slice() else {
                panic!(
                    "Connect exactly one DSC 301 HD front USB control port. Candidates: {candidates:#?}"
                );
            };
            (*device).clone()
        }

        #[test]
        #[ignore = "requires one DSC 301 HD front USB control connection, tty read/write permission, and no competing scaler client; enables mode 3, refreshes/reads cached status, checks signal separately, and reopens without changing video settings or requiring a video source"]
        fn extron_scaler_read_only_status_and_reopen() {
            let device = scaler_device();
            let mut scaler: Box<dyn ScalerBackend + Send> =
                Box::new(ExtronScaler::new(Duration::from_secs(5)).unwrap());
            for _ in 0..2 {
                scaler.open(&device).unwrap_or_else(|e| panic!("Cannot initialize {}: {e}. Check tty permissions and competing control clients", device.devnode.display()));
                let identity = scaler.identity().expect("Open succeeded without identity");
                assert_eq!(identity.part_number, "60-1253-01");
                println!("Scaler identity: {identity:?}");
                assert!(scaler.status().is_none());
                let checked = scaler.check_signal().expect("Initial signal check failed");
                assert!(checked.signal.is_none());
                println!("Signal check before source selection is known: {checked:?}");
                for _ in 0..2 {
                    let started = Instant::now();
                    // A changing source may invalidate a snapshot; bound retries without
                    // sleeps or assumptions about the attached source's mode/presence.
                    let mut status = None;
                    for _ in 0..3 {
                        match scaler.refresh() {
                            Ok(()) => {
                                status = scaler.status().cloned();
                                break;
                            }
                            Err(ScalerError::ChangedDuringQuery) => continue,
                            Err(error) => panic!("Scaler read-only status failed: {error}"),
                        }
                    }
                    let status = status.expect("Scaler changed during all three status attempts");
                    assert!(status.sampled_at >= started && status.sampled_at <= Instant::now());
                    assert!(status.signal.is_some());
                    let identity = scaler.identity().unwrap();
                    assert!(identity.input_name(status.selected_input).is_some());
                    println!("Scaler status: {status:#?}");
                }
                let before = scaler.status().unwrap().clone();
                let checked = scaler
                    .check_signal()
                    .expect("Cached-source signal check failed");
                assert!(checked.sampled_at >= before.sampled_at);
                if let Some(signal) = checked.signal {
                    assert_eq!(signal.input, before.selected_input);
                }
                let after = scaler.status().unwrap();
                assert_eq!(after.sampled_at, before.sampled_at);
                assert_eq!(after.output_timing, before.output_timing);
                if let Some(signal) = checked.signal {
                    assert_eq!(after.signal.unwrap().present, signal.present);
                    assert_eq!(after.signal.unwrap().sampled_at, checked.sampled_at);
                }
                println!("Signal check without timing/geometry refresh: {checked:?}");
                println!(
                    "Idle change hint: {:?}",
                    scaler
                        .wait_for_change(Duration::from_millis(150))
                        .expect("Idle receive failed")
                );
                scaler.close();
                assert!(scaler.identity().is_none());
                assert!(scaler.status().is_none());
                assert!(matches!(scaler.refresh(), Err(ScalerError::NotOpen)));
            }
        }

        fn await_sample(
            monitor: &ThreadedScalerMonitor,
            wakeup: &Receiver<()>,
            since: Instant,
        ) -> ScalerSample {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let status = monitor.current_status();
                assert!(
                    !matches!(
                        status.state,
                        ScalerMonitorState::Failed | ScalerMonitorState::Stopped
                    ),
                    "Scaler monitor failed: {status:?}"
                );
                if let Some(sample) = status.latest
                    && status.state == ScalerMonitorState::Ready
                    && sample.generation == status.generation
                    && sample.status.sampled_at >= since
                {
                    return sample;
                }
                wakeup.recv_deadline(deadline).expect("No fresh scaler sample before deadline; check USB connection, permissions, and competing clients");
            }
        }

        fn await_idle_heartbeat(
            monitor: &ThreadedScalerMonitor,
            wakeup: &Receiver<()>,
            previous: &ScalerSample,
        ) -> ScalerSample {
            let deadline = Instant::now() + Duration::from_secs(20);
            let since = Instant::now();
            loop {
                let status = monitor.current_status();
                assert_eq!(
                    status.state,
                    ScalerMonitorState::Ready,
                    "Scaler failed during idle heartbeat: {status:?}"
                );
                assert!(
                    status.last_error.is_none(),
                    "Scaler heartbeat error: {status:?}"
                );
                if let Some(sample) = status.latest
                    && sample
                        .status
                        .signal
                        .is_some_and(|signal| signal.sampled_at >= since)
                {
                    let mut expected = previous.clone();
                    expected.status.signal = sample.status.signal;
                    assert_eq!(
                        sample, expected,
                        "Source changed during idle observation; rerun with stable source presence/timing"
                    );
                    return sample;
                }
                wakeup
                    .recv_deadline(deadline)
                    .expect("No idle 0LS heartbeat within 20 seconds; check USB communication");
            }
        }

        fn await_state(
            monitor: &ThreadedScalerMonitor,
            wakeup: &Receiver<()>,
            expected: ScalerMonitorState,
        ) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let status = monitor.current_status();
                if status.state == expected {
                    return;
                }
                assert!(
                    !matches!(
                        status.state,
                        ScalerMonitorState::Failed | ScalerMonitorState::Stopped
                    ),
                    "Scaler monitor failed waiting for {expected:?}: {status:?}"
                );
                wakeup
                    .recv_deadline(deadline)
                    .expect("Scaler monitor state transition timed out");
            }
        }

        #[test]
        #[ignore = "requires one DSC 301 HD front USB control connection, tty read/write permission, and no competing scaler client; enables notification mode 3 and stable source presence/timing; verifies worker reads, explicit refresh, idle heartbeat, close/reopen, and shutdown without changing video settings or manual actions"]
        fn extron_scaler_monitor_status_refresh_and_reopen() {
            let device = scaler_device();
            let backend: Box<dyn ScalerBackend + Send> =
                Box::new(ExtronScaler::new(Duration::from_secs(5)).unwrap());
            let mut monitor =
                ThreadedScalerMonitor::spawn(backend).expect("Cannot create scaler worker");
            let (sender, wakeup) = bounded(1);
            monitor.set_wakeup(sender);
            for cycle in 0..2 {
                let opened = Instant::now();
                monitor
                    .open(device.clone())
                    .expect("Cannot submit scaler open");
                let first = await_sample(&monitor, &wakeup, opened);
                let status = monitor.current_status();
                assert_eq!(status.identity.as_ref().unwrap().part_number, "60-1253-01");
                println!("Scaler worker identity: {:?}", status.identity);
                println!("Scaler worker initial sample: {first:?}");
                let refreshed = Instant::now();
                monitor.request_refresh();
                let second = await_sample(&monitor, &wakeup, refreshed);
                assert_eq!(first.generation, second.generation);
                println!("Scaler worker refreshed sample: {second:?}");
                let retained = if cycle == 0 {
                    // No request: only signal freshness should advance while idle.
                    let autonomous = await_idle_heartbeat(&monitor, &wakeup, &second);
                    assert_eq!(autonomous.generation, first.generation);
                    println!("Scaler worker idle heartbeat: {autonomous:?}");
                    autonomous
                } else {
                    second
                };
                monitor.close().expect("Cannot submit scaler close");
                await_state(&monitor, &wakeup, ScalerMonitorState::Closed);
                assert_eq!(monitor.current_status().latest, Some(retained));
            }
            monitor.request_shutdown();
            await_state(&monitor, &wakeup, ScalerMonitorState::Stopped);
        }
    }
}
