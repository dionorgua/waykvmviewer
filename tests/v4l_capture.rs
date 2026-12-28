#![forbid(unsafe_code)]

mod hardware {
    mod automatic {
        mod video {
            use waykvmviewer::{discovery::discover, hardware::V4lCapture};

            #[test]
            #[ignore = "requires one KVM-Go HOST USB connection, access to its video capture node, the GStreamer v4l2 plugin, and no competing capture client; opens/queries/closes the node twice without starting a video stream"]
            fn v4l_capture_capabilities_and_reopen() {
                let devices = discover().expect("Cannot enumerate KVM-Go capture endpoints");
                let captures = V4lCapture::find(&devices);
                assert_eq!(
                    captures.len(),
                    1,
                    "Expected one KVM-Go capture endpoint; connect HOST USB. Candidates: {captures:#?}"
                );
                let path = &captures[0].devnode;
                for attempt in 1..=2 {
                    let caps = V4lCapture::query_capabilities(path).unwrap_or_else(|error| {
                        panic!(
                            "{error}. Check video-node permissions and competing capture clients"
                        );
                    });
                    println!(
                        "Capture {} attempt {attempt}: {} capability structures",
                        path.display(),
                        caps.size()
                    );
                    assert!(
                        caps.iter().any(|mode| mode.has_field("width")
                            && mode.has_field("height")
                            && mode.has_field("framerate")),
                        "No advertised dimensions/frame rates: {caps}"
                    );
                    for (mode, features) in caps.iter_with_features() {
                        println!("[{features}]: {mode}");
                    }
                }
            }
        }
    }
}
