#![forbid(unsafe_code)]

mod hardware {
    mod automatic {
        mod video {
            mod screenshot_support {
                use gstreamer::{self as gst, prelude::*};
                use std::{
                    fs, io,
                    path::{Path, PathBuf},
                    sync::atomic::{AtomicU64, Ordering},
                    time::{Duration, Instant},
                };
                use waykvmviewer::{
                    application::capture::{query_config, query_supported_modes},
                    cli::CapturePixelFormat,
                    discovery::discover,
                    gpu::{HardwareDevice, HardwareInventory},
                    hardware::V4lCapture,
                    query_compositor_dmabuf_formats,
                };
                use wayland_video::{
                    CaptureConfig, CaptureFormat, CaptureSession, DEFAULT_PLAYBACK_ORDER,
                    HardwareBackend, HardwareOutput, HardwarePlaybackConfig, PipelineRecipe,
                    PlaybackPath, ScreenshotRequest, recipes,
                };

                static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

                #[derive(Clone, Copy, Debug, PartialEq, Eq)]
                pub(super) enum ExpectedRecipe {
                    Direct,
                    Software,
                    Hardware {
                        backend: HardwareBackend,
                        output: HardwareOutput,
                    },
                }

                impl ExpectedRecipe {
                    pub(super) const fn label(self) -> &'static str {
                        match self {
                            Self::Direct => "direct",
                            Self::Software => "software",
                            Self::Hardware {
                                output: HardwareOutput::Dmabuf,
                                ..
                            } => "hardware-dmabuf",
                            Self::Hardware {
                                output: HardwareOutput::SystemBgra,
                                ..
                            } => "hardware-system-copy",
                        }
                    }

                    const fn requires_dmabuf_modifier(self) -> bool {
                        matches!(
                            self,
                            Self::Hardware {
                                output: HardwareOutput::Dmabuf,
                                ..
                            }
                        )
                    }

                    fn matches(self, recipe: &PipelineRecipe) -> bool {
                        match self {
                            Self::Direct => {
                                recipe.kind == PlaybackPath::Direct && recipe.hardware.is_none()
                            }
                            Self::Software => {
                                recipe.kind == PlaybackPath::Software && recipe.hardware.is_none()
                            }
                            Self::Hardware { backend, output } => {
                                recipe.kind == PlaybackPath::Hardware
                                    && recipe.hardware.as_ref().is_some_and(|hardware| {
                                        hardware.backend == backend && hardware.output == output
                                    })
                            }
                        }
                    }
                }

                pub(super) fn capture_device() -> io::Result<PathBuf> {
                    let devices = discover()?;
                    let captures = V4lCapture::find(&devices);
                    match captures.as_slice() {
                        [] => Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            "Connect one KVM-Go HOST USB capture device with a video source",
                        )),
                        [device] => Ok(device.devnode.clone()),
                        _ => Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("Expected one KVM-Go capture endpoint, found {captures:?}"),
                        )),
                    }
                }

                fn format_from_pixel(format: CapturePixelFormat) -> CaptureFormat {
                    match format {
                        CapturePixelFormat::Nv12 => CaptureFormat::Nv12,
                        CapturePixelFormat::Yuyv => CaptureFormat::Yuyv,
                        CapturePixelFormat::Mjpeg => CaptureFormat::Mjpeg,
                    }
                }

                fn capture_config_for_format(
                    device: &Path,
                    format: CaptureFormat,
                ) -> io::Result<CaptureConfig> {
                    let modes = query_supported_modes(device)?;
                    let mode = modes
                        .into_iter()
                        .find(|mode| format_from_pixel(mode.format) == format)
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::Unsupported,
                                format!(
                                    "Capture device {} does not advertise {format}",
                                    device.display()
                                ),
                            )
                        })?;
                    Ok(CaptureConfig {
                        device: device.to_path_buf(),
                        caps: mode.caps().clone(),
                    })
                }

                fn intel_context() -> io::Result<(HardwareDevice, HardwarePlaybackConfig)> {
                    let inventory = HardwareInventory::discover();
                    let intel: Vec<&HardwareDevice> = inventory
                        .devices
                        .iter()
                        .filter(|gpu| match gpu {
                            HardwareDevice::VaApi {
                                vendor_id, name, ..
                            } => {
                                *vendor_id == Some(0x8086)
                                    || (vendor_id.is_none()
                                        && name.as_deref().is_some_and(|name| {
                                            name.to_ascii_lowercase().contains("intel")
                                        }))
                            }
                            HardwareDevice::V4l2Convert { .. } => false,
                        })
                        .collect();
                    match intel.as_slice() {
                        [] => Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            "Requires an Intel GPU (PCI vendor 0x8086)",
                        )),
                        [gpu] => {
                            let gpu = (*gpu).clone();
                            let config =
                                inventory.playback_config(Some(gpu.device().to_path_buf()));
                            Ok((gpu, config))
                        }
                        _ => Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("Expected one Intel GPU, found {intel:?}"),
                        )),
                    }
                }

                fn pi4_context() -> io::Result<HardwarePlaybackConfig> {
                    let inventory = HardwareInventory::discover();
                    let converters = inventory
                        .devices
                        .iter()
                        .filter(|device| matches!(device, HardwareDevice::V4l2Convert { .. }))
                        .count();
                    if converters == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            "Requires a V4L2 converter (Raspberry Pi 4 bcm2835-codec)",
                        ));
                    }
                    Ok(inventory.playback_config(None))
                }

                fn select_recipe(
                    candidates: impl IntoIterator<Item = PipelineRecipe>,
                    expected: ExpectedRecipe,
                    gpu_node: Option<&Path>,
                ) -> io::Result<PipelineRecipe> {
                    let matching: Vec<PipelineRecipe> = candidates
                        .into_iter()
                        .filter(|recipe| {
                            expected.matches(recipe)
                                && gpu_node.is_none_or(|node| {
                                    recipe
                                        .hardware
                                        .as_ref()
                                        .is_none_or(|hardware| hardware.device == node)
                                })
                        })
                        .collect();
                    match matching.as_slice() {
                        [recipe] => Ok(recipe.clone()),
                        [] => Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            format!(
                                "Expected {} recipe was not generated for this capture format/GPU",
                                expected.label()
                            ),
                        )),
                        _ => Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "Expected one {} recipe, found {}",
                                expected.label(),
                                matching.len()
                            ),
                        )),
                    }
                }

                fn temp_directory(label: &str) -> io::Result<PathBuf> {
                    let id = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
                    let path = std::env::temp_dir().join(format!(
                        "waykvmviewer-hw-screenshot-{}-{id}-{label}",
                        std::process::id()
                    ));
                    fs::create_dir_all(&path)?;
                    Ok(path)
                }

                fn png_dimensions(path: &Path) -> io::Result<(u32, u32)> {
                    let bytes = fs::read(path)?;
                    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") || bytes.len() < 24 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("{} is not a PNG image", path.display()),
                        ));
                    }
                    Ok((
                        u32::from_be_bytes(bytes[16..20].try_into().unwrap()),
                        u32::from_be_bytes(bytes[20..24].try_into().unwrap()),
                    ))
                }

                fn caps_dimensions(caps: &gst::Caps) -> io::Result<(u32, u32)> {
                    let mode = caps
                        .structure(0)
                        .ok_or_else(|| io::Error::other("Frame has no caps structure"))?;
                    let width = mode
                        .get::<i32>("width")
                        .map_err(|_| io::Error::other("Frame caps have no width"))?;
                    let height = mode
                        .get::<i32>("height")
                        .map_err(|_| io::Error::other("Frame caps have no height"))?;
                    u32::try_from(width)
                        .ok()
                        .zip(u32::try_from(height).ok())
                        .ok_or_else(|| io::Error::other("Frame caps have invalid dimensions"))
                }

                fn decode_png_rgb(path: &Path, width: usize, height: usize) -> io::Result<Vec<u8>> {
                    let rgb_caps: gst::Caps = gst::Caps::builder("video/x-raw")
                        .field("format", "RGB")
                        .field("width", width as i32)
                        .field("height", height as i32)
                        .build();
                    let output = path.with_extension("rgb");
                    let pipeline = gst::Pipeline::new();
                    let source = gst::ElementFactory::make("filesrc")
                        .name("hw-png-source")
                        .property(
                            "location",
                            path.to_str().ok_or_else(|| {
                                io::Error::new(
                                    io::ErrorKind::InvalidInput,
                                    "screenshot path is not UTF-8",
                                )
                            })?,
                        )
                        .build()
                        .map_err(io::Error::other)?;
                    let decoder = gst::ElementFactory::make("pngdec")
                        .name("hw-png-decoder")
                        .build()
                        .map_err(io::Error::other)?;
                    let converter = gst::ElementFactory::make("videoconvert")
                        .name("hw-png-converter")
                        .build()
                        .map_err(io::Error::other)?;
                    let filter = gst::ElementFactory::make("capsfilter")
                        .name("hw-png-rgb")
                        .property("caps", &rgb_caps)
                        .build()
                        .map_err(io::Error::other)?;
                    let sink = gst::ElementFactory::make("filesink")
                        .name("hw-png-sink")
                        .property(
                            "location",
                            output.to_str().ok_or_else(|| {
                                io::Error::new(io::ErrorKind::InvalidInput, "RGB path is not UTF-8")
                            })?,
                        )
                        .property("sync", false)
                        .build()
                        .map_err(io::Error::other)?;
                    pipeline
                        .add_many([&source, &decoder, &converter, &filter, &sink])
                        .map_err(io::Error::other)?;
                    gst::Element::link_many([&source, &decoder, &converter, &filter, &sink])
                        .map_err(io::Error::other)?;
                    let bus = pipeline
                        .bus()
                        .ok_or_else(|| io::Error::other("PNG decode pipeline has no bus"))?;
                    pipeline
                        .set_state(gst::State::Playing)
                        .map_err(io::Error::other)?;
                    let message = bus
                        .timed_pop_filtered(
                            Some(gst::ClockTime::from_seconds(5)),
                            &[gst::MessageType::Eos, gst::MessageType::Error],
                        )
                        .ok_or_else(|| {
                            io::Error::new(io::ErrorKind::TimedOut, "PNG decode timed out")
                        })?;
                    let failure = match message.view() {
                        gst::MessageView::Error(error) => {
                            Some(format!("{} ({:?})", error.error(), error.debug()))
                        }
                        _ => None,
                    };
                    pipeline
                        .set_state(gst::State::Null)
                        .map_err(io::Error::other)?;
                    if let Some(failure) = failure {
                        return Err(io::Error::other(format!("PNG decode failed: {failure}")));
                    }
                    let bytes = fs::read(&output)?;
                    let _ = fs::remove_file(&output);
                    let row_bytes = width * 3;
                    let tight = row_bytes * height;
                    if bytes.len() == tight {
                        return Ok(bytes);
                    }
                    let aligned_stride = row_bytes.div_ceil(4) * 4;
                    if bytes.len() == aligned_stride * height {
                        let mut rgb = Vec::with_capacity(tight);
                        for row in 0..height {
                            let start = row * aligned_stride;
                            rgb.extend_from_slice(&bytes[start..start + row_bytes]);
                        }
                        return Ok(rgb);
                    }
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "Unexpected decoded RGB size {} for {width}x{height}",
                            bytes.len()
                        ),
                    ))
                }

                fn run_screenshot_case(
                    capture: &CaptureConfig,
                    recipe: &PipelineRecipe,
                    label: &str,
                ) -> io::Result<()> {
                    let _ = env_logger::Builder::from_env(
                        env_logger::Env::default().default_filter_or("warn,waykvmviewer=info"),
                    )
                    .is_test(true)
                    .try_init();
                    eprintln!(
                        "[WAITING] {label}: format={}, path={:?}, hardware={:?}, device={}",
                        recipe.format,
                        recipe.kind,
                        recipe.hardware,
                        capture.device.display()
                    );
                    let session = CaptureSession::start(capture, recipe)?;
                    // V4L2 capture can deliver a couple of blank startup buffers before
                    // the active desktop/content appears; wait for the stream to settle.
                    let mut frame = None;
                    for _ in 0..10 {
                        frame = Some(
                            session
                                .wait_for_frame(Duration::from_secs(15))
                                .map_err(io::Error::other)?,
                        );
                    }
                    let frame = frame.ok_or_else(|| io::Error::other("No frame was received"))?;
                    let expected = caps_dimensions(&frame.caps)?;
                    let directory = temp_directory(label)?;
                    let deadline = Instant::now() + Duration::from_secs(10);
                    let (path, dimensions) = loop {
                        session
                            .request_screenshot(ScreenshotRequest {
                                directory: directory.clone(),
                                output_dimensions: None,
                                region: None,
                            })
                            .map_err(io::Error::other)?;
                        let path = session
                            .wait_for_screenshot(Duration::from_secs(15))
                            .map_err(io::Error::other)?;
                        let dimensions = png_dimensions(&path)?;
                        if dimensions != expected {
                            return Err(io::Error::other(format!(
                                "{label}: screenshot dimensions {dimensions:?} do not match frame dimensions {expected:?}"
                            )));
                        }
                        let rgb =
                            decode_png_rgb(&path, dimensions.0 as usize, dimensions.1 as usize)?;
                        if rgb.iter().any(|&channel| channel > 32) {
                            break (path, dimensions);
                        }
                        let _ = fs::remove_file(&path);
                        if Instant::now() >= deadline {
                            return Err(io::Error::other(format!(
                                "{label}: screenshot remained blank after waiting for active video"
                            )));
                        }
                        session
                            .wait_for_fresh_frame(Duration::from_secs(5))
                            .map_err(io::Error::other)?;
                    };
                    eprintln!(
                        "[OK] {label}: saved {} ({}x{})",
                        path.display(),
                        dimensions.0,
                        dimensions.1
                    );
                    session.stop()?;
                    fs::remove_dir_all(directory)?;
                    Ok(())
                }

                pub(super) fn basic_capture_case() -> io::Result<()> {
                    let device = capture_device()?;
                    let capture = query_config(device)?;
                    let format = CaptureFormat::from_caps(&capture.caps)?;
                    let compositor_formats =
                        query_compositor_dmabuf_formats().map_err(|error| {
                            io::Error::other(format!(
                                "Cannot query compositor DMA-BUF feedback: {error}"
                            ))
                        })?;
                    let gpu = HardwareInventory::discover()
                        .playback_config(None)
                        .with_compositor_formats(compositor_formats.as_ref());
                    let recipe = recipes(format, DEFAULT_PLAYBACK_ORDER, &gpu)
                        .into_iter()
                        .next()
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::Unsupported,
                                format!("No capture recipe is available for {format}"),
                            )
                        })?;
                    run_screenshot_case(&capture, &recipe, &format!("basic-{format}"))
                }

                fn run_configured_case(
                    context: &str,
                    format: CaptureFormat,
                    expected: ExpectedRecipe,
                    selected_device: Option<&Path>,
                    hardware: HardwarePlaybackConfig,
                ) -> io::Result<()> {
                    let compositor_formats =
                        query_compositor_dmabuf_formats().map_err(|error| {
                            io::Error::other(format!(
                                "Cannot query compositor DMA-BUF feedback: {error}"
                            ))
                        })?;
                    let hardware = hardware.with_compositor_formats(compositor_formats.as_ref());
                    let device = capture_device()?;
                    let capture = capture_config_for_format(&device, format)?;
                    let recipe = select_recipe(
                        recipes(format, DEFAULT_PLAYBACK_ORDER, &hardware),
                        expected,
                        selected_device,
                    )?;
                    if expected.requires_dmabuf_modifier()
                        && !recipe.snippet.contains("drm-format=")
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            format!(
                                "{}: compositor DMA-BUF feedback is unavailable; cannot exercise the production format/modifier recipe",
                                expected.label()
                            ),
                        ));
                    }
                    run_screenshot_case(
                        &capture,
                        &recipe,
                        &format!("{context}-{format}-{}", expected.label()),
                    )
                }

                pub(super) fn run_intel_case(
                    format: CaptureFormat,
                    expected: ExpectedRecipe,
                ) -> io::Result<()> {
                    let (intel, hardware) = intel_context()?;
                    run_configured_case("intel", format, expected, Some(intel.device()), hardware)
                }

                pub(super) fn run_pi4_case(
                    format: CaptureFormat,
                    expected: ExpectedRecipe,
                ) -> io::Result<()> {
                    run_configured_case("pi4", format, expected, None, pi4_context()?)
                }
            }

            mod common {
                use super::screenshot_support::basic_capture_case;

                #[test]
                #[ignore = "requires one KVM-Go HOST USB capture endpoint with an attached video source, capture permissions, and GStreamer v4l2/software plugins; opens a temporary Waylandsink surface for one explicit capture recipe and validates a PNG screenshot; close other capture clients and run hardware tests serially"]
                fn basic_capture_screenshot() -> std::io::Result<()> {
                    basic_capture_case()
                }
            }

            mod intel {
                use super::screenshot_support::{ExpectedRecipe, run_intel_case};
                use std::io;
                use wayland_video::{CaptureFormat, HardwareBackend, HardwareOutput};

                const HARDWARE_DMABUF: ExpectedRecipe = ExpectedRecipe::Hardware {
                    backend: HardwareBackend::VaApi,
                    output: HardwareOutput::Dmabuf,
                };
                const HARDWARE_SYSTEM_COPY: ExpectedRecipe = ExpectedRecipe::Hardware {
                    backend: HardwareBackend::VaApi,
                    output: HardwareOutput::SystemBgra,
                };

                macro_rules! intel_case {
                ($name:ident, $format:expr, $recipe:expr) => {
                    #[test]
                    #[ignore = "requires one Intel GPU with VA-API postproc and one KVM-Go HOST USB capture endpoint with an attached video source; opens a temporary Waylandsink surface for one explicit Intel capture recipe and validates a PNG screenshot; close other capture clients and run hardware tests serially"]
                    fn $name() -> io::Result<()> {
                        run_intel_case($format, $recipe)
                    }
                };
            }

                intel_case!(nv12_direct, CaptureFormat::Nv12, ExpectedRecipe::Direct);
                intel_case!(nv12_software, CaptureFormat::Nv12, ExpectedRecipe::Software);
                intel_case!(nv12_hardware_dmabuf, CaptureFormat::Nv12, HARDWARE_DMABUF);
                intel_case!(
                    nv12_hardware_system_copy,
                    CaptureFormat::Nv12,
                    HARDWARE_SYSTEM_COPY
                );
                intel_case!(yuyv_direct, CaptureFormat::Yuyv, ExpectedRecipe::Direct);
                intel_case!(yuyv_software, CaptureFormat::Yuyv, ExpectedRecipe::Software);
                intel_case!(yuyv_hardware_dmabuf, CaptureFormat::Yuyv, HARDWARE_DMABUF);
                intel_case!(
                    yuyv_hardware_system_copy,
                    CaptureFormat::Yuyv,
                    HARDWARE_SYSTEM_COPY
                );
                intel_case!(
                    mjpeg_software,
                    CaptureFormat::Mjpeg,
                    ExpectedRecipe::Software
                );
                intel_case!(mjpeg_hardware_dmabuf, CaptureFormat::Mjpeg, HARDWARE_DMABUF);
                intel_case!(
                    mjpeg_hardware_system_copy,
                    CaptureFormat::Mjpeg,
                    HARDWARE_SYSTEM_COPY
                );
            }

            mod pi4 {
                use super::screenshot_support::{ExpectedRecipe, run_pi4_case};
                use std::io;
                use wayland_video::{CaptureFormat, HardwareBackend, HardwareOutput};

                const HARDWARE_DMABUF: ExpectedRecipe = ExpectedRecipe::Hardware {
                    backend: HardwareBackend::V4l2Convert,
                    output: HardwareOutput::Dmabuf,
                };

                macro_rules! pi4_case {
                    ($name:ident, $format:expr, $recipe:expr) => {
                        #[test]
                        #[ignore = "requires a Raspberry Pi 4 with a V4L2 converter, compositor DMA-BUF support, one KVM-Go HOST USB capture endpoint with an attached video source, and GStreamer v4l2/software plugins; opens a temporary Waylandsink surface for one explicit capture recipe and validates a PNG screenshot; close other capture clients and run hardware tests serially"]
                        fn $name() -> io::Result<()> {
                            run_pi4_case($format, $recipe)
                        }
                    };
                }

                pi4_case!(nv12_direct, CaptureFormat::Nv12, ExpectedRecipe::Direct);
                pi4_case!(nv12_software, CaptureFormat::Nv12, ExpectedRecipe::Software);
                pi4_case!(nv12_hardware_dmabuf, CaptureFormat::Nv12, HARDWARE_DMABUF);
                pi4_case!(yuyv_direct, CaptureFormat::Yuyv, ExpectedRecipe::Direct);
                pi4_case!(yuyv_software, CaptureFormat::Yuyv, ExpectedRecipe::Software);
                pi4_case!(yuyv_hardware_dmabuf, CaptureFormat::Yuyv, HARDWARE_DMABUF);
                pi4_case!(
                    mjpeg_software,
                    CaptureFormat::Mjpeg,
                    ExpectedRecipe::Software
                );
            }
        }
    }
}
