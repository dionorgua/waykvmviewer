#![forbid(unsafe_code)]

mod hardware {
    mod automatic {
        use crossbeam_channel::{Receiver, bounded};
        use std::time::{Duration, Instant};
        use waykvmviewer::device::Device;
        use waykvmviewer::discovery::discover;
        use waykvmviewer::hardware::{
            Ms21xxMetadata, ThreadedVideoMetadataMonitor, VideoMetadata, VideoMetadataBackend,
            VideoMetadataMonitor, VideoMetadataNotification, VideoMetadataState,
        };

        fn metadata_device() -> Device {
            let _ = env_logger::builder().is_test(true).try_init();
            let mut devices = discover().expect("Cannot enumerate the KVM-Go metadata endpoint");
            devices.retain(|device| !Ms21xxMetadata::find(std::slice::from_ref(device)).is_empty());
            assert_eq!(
                devices.len(),
                1,
                "Expected exactly one KVM-Go MS2130S metadata endpoint; connect HOST USB. Candidates: {devices:#?}"
            );
            devices.pop().unwrap()
        }

        #[test]
        #[ignore = "requires one KVM-Go HOST USB connection, read/write access to its capture-control hidraw endpoint, and no competing metadata/firmware client; reads metadata without changing capture or firmware"]
        fn ms21xx_metadata_query_and_reopen() {
            let device = metadata_device();
            let mut backend = Ms21xxMetadata::new(Duration::from_secs(2)).unwrap();
            for _ in 0..2 {
                backend.open(&device).unwrap_or_else(|error| {
                    panic!("Cannot open {}: {error:?}. Check hidraw read/write permission and competing clients", device.devnode.display());
                });
                let started = Instant::now();
                let metadata = backend.query().expect("MS2130S metadata query failed");
                assert!(metadata.last_updated >= started);
                assert!(metadata.last_updated <= Instant::now());
                println!("MS2130S {}: {metadata:?}", device.devnode.display());
                // Signal absence and zero values are valid results. This checks
                // access/reopen only; an independently known source mode is
                // required to verify the interpreted geometry, rate, and clock.
                backend.close();
            }
        }

        fn next_metadata(
            monitor: &mut ThreadedVideoMetadataMonitor,
            wakeup: &Receiver<()>,
            deadline: Instant,
        ) -> VideoMetadata {
            loop {
                while let Some(notification) = monitor.poll_notification() {
                    match notification {
                        VideoMetadataNotification::MetadataUpdated(metadata) => return metadata,
                        VideoMetadataNotification::Failure(error) => {
                            panic!(
                                "Threaded MS2130S metadata failed: {error:?}. Check hidraw permission and competing clients"
                            );
                        }
                        VideoMetadataNotification::StateChanged(VideoMetadataState::Stopped) => {
                            panic!("Metadata worker stopped before returning hardware metadata");
                        }
                        VideoMetadataNotification::StateChanged(_) => {}
                    }
                }
                wakeup
                    .recv_deadline(deadline)
                    .expect("Timed out waiting for MS2130S metadata");
            }
        }

        #[test]
        #[ignore = "requires one KVM-Go HOST USB connection, read/write access to capture-control hidraw, and no competing metadata/firmware client; verifies worker metadata publication, burst request, and shutdown without changing capture or firmware"]
        fn ms2130_threaded_metadata_monitor() {
            let device = metadata_device();
            let path = device.devnode.clone();
            let backend = Ms21xxMetadata::new(Duration::from_secs(2)).unwrap();
            let mut monitor = ThreadedVideoMetadataMonitor::spawn(backend)
                .expect("Cannot start the metadata worker");
            let (sender, wakeup) = bounded(1);
            monitor.set_wakeup(sender);
            let requested = Instant::now();
            monitor.open(device).expect("Cannot submit metadata open");
            let deadline = Instant::now() + Duration::from_secs(15);
            let first = next_metadata(&mut monitor, &wakeup, deadline);
            assert!(first.last_updated >= requested);
            println!("Threaded MS2130S {}: {first:?}", path.display());
            monitor.request_burst_until(Instant::now() + Duration::from_secs(5));
            let second = next_metadata(&mut monitor, &wakeup, deadline);
            assert!(second.last_updated >= first.last_updated);
            assert!(second.last_updated <= Instant::now());
            println!("Threaded MS2130S {}: {second:?}", path.display());
            monitor.request_shutdown();
            let deadline = Instant::now() + Duration::from_secs(15);
            while monitor.current_status().state != VideoMetadataState::Stopped {
                wakeup
                    .recv_deadline(deadline)
                    .expect("Metadata worker did not finish shutdown");
            }
            // This verifies worker access and shutdown, not source-mode accuracy,
            // polling latency, physical unplug/replug, or long-term reliability.
        }
    }
}
