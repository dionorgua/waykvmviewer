#![forbid(unsafe_code)]

mod hardware {
    mod automatic {
        use std::time::{Duration, Instant};
        use waykvmviewer::discovery::discover;
        use waykvmviewer::hardware::{Ms2130Metadata, VideoMetadataBackend};

        #[test]
        #[ignore = "requires one KVM-Go HOST USB connection, read/write access to its capture-control hidraw endpoint, and no competing metadata/firmware client; reads metadata without changing capture or firmware"]
        fn ms2130_metadata_query_and_reopen() {
            let _ = env_logger::builder().is_test(true).try_init();
            let devices = discover().expect("Cannot enumerate the KVM-Go metadata endpoint");
            let candidates = Ms2130Metadata::find(&devices);
            assert_eq!(
                candidates.len(),
                1,
                "Expected exactly one KVM-Go MS2130S metadata endpoint; connect HOST USB. Candidates: {candidates:#?}"
            );
            let device = candidates[0];
            let mut backend = Ms2130Metadata::new(Duration::from_secs(2)).unwrap();
            for _ in 0..2 {
                backend.open(device).unwrap_or_else(|error| {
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
    }
}
