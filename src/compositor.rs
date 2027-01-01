//! Per-surface Wayland DMA-BUF feedback parsing and GPU preference selection.

use std::io;
use std::{
    fs::File,
    mem,
    os::{fd::OwnedFd, unix::fs::FileExt},
};
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_compositor, wl_registry, wl_surface},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_dmabuf_feedback_v1::{self, TrancheFlags, ZwpLinuxDmabufFeedbackV1},
    zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
};
use wayland_video::{CompositorDmabufFormats, DmabufFormat, HardwarePipelineCapabilities};

/// One preference tranche from compositor DMA-BUF feedback.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FeedbackTranche {
    pub device: u64,
    pub scanout: bool,
    pub sampling: bool,
    /// Indices into `CompositorFeedback::format_table`.
    pub formats: Vec<u16>,
}

/// Complete feedback snapshot delivered by a `done` event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CompositorFeedback {
    pub main_device: Option<u64>,
    pub tranches: Vec<FeedbackTranche>,
    pub format_table: Vec<DmabufFormat>,
}

impl CompositorFeedback {
    /// Choose the GPU most likely to own compositor sampling/display.
    ///
    /// Version 6 prefers the first sampling tranche; older feedback falls back
    /// to the advertised main device, then the first tranche.
    pub(crate) fn preferred_device(&self) -> Option<u64> {
        if let Some(tranche) = self.tranches.iter().find(|tranche| tranche.sampling) {
            return Some(tranche.device);
        }
        if let Some(device) = self.main_device {
            return Some(device);
        }
        self.tranches.first().map(|tranche| tranche.device)
    }

    /// Advertised format+modifier pairs for the preferred display device, in
    /// tranche preference order without duplicates.
    pub(crate) fn preferred_formats(&self) -> Vec<DmabufFormat> {
        let Some(device) = self.preferred_device() else {
            return Vec::new();
        };
        let has_sampling = self.tranches.iter().any(|tranche| tranche.sampling);
        let mut formats = Vec::new();
        for tranche in self
            .tranches
            .iter()
            .filter(|tranche| tranche.device == device && (!has_sampling || tranche.sampling))
        {
            for &index in &tranche.formats {
                if let Some(format) = self.format_table.get(usize::from(index))
                    && !formats.contains(format)
                {
                    formats.push(*format);
                }
            }
        }
        formats
    }

    /// All format+modifier pairs advertised by any tranche, without duplicates.
    pub(crate) fn supported_formats(&self) -> Vec<DmabufFormat> {
        let mut formats = Vec::new();
        for tranche in &self.tranches {
            for &index in &tranche.formats {
                if let Some(format) = self.format_table.get(usize::from(index))
                    && !formats.contains(format)
                {
                    formats.push(*format);
                }
            }
        }
        formats
    }
}

#[derive(Default)]
struct PendingFeedback {
    main_device: Option<u64>,
    tranches: Vec<FeedbackTranche>,
    current: FeedbackTranche,
}

/// Accumulates protocol events and exposes the last complete feedback snapshot.
#[derive(Default)]
pub(crate) struct CompositorFeedbackState {
    pending: PendingFeedback,
    format_table: Vec<DmabufFormat>,
    snapshot: Option<CompositorFeedback>,
}

impl CompositorFeedbackState {
    pub(crate) fn snapshot(&self) -> Option<&CompositorFeedback> {
        self.snapshot.as_ref()
    }

    /// Applies one feedback event; returns true when a complete snapshot was
    /// replaced by a `done` event.
    pub(crate) fn handle_event(&mut self, event: zwp_linux_dmabuf_feedback_v1::Event) -> bool {
        match event {
            zwp_linux_dmabuf_feedback_v1::Event::Done => {
                let feedback = CompositorFeedback {
                    main_device: self.pending.main_device.take(),
                    tranches: mem::take(&mut self.pending.tranches),
                    format_table: self.format_table.clone(),
                };
                log::debug!(
                    "Compositor DMA-BUF feedback: preferred_device={:?}, tranches={}, formats={}, preferred_formats={}",
                    feedback.preferred_device(),
                    feedback.tranches.len(),
                    feedback.format_table.len(),
                    feedback.preferred_formats().len(),
                );
                for (index, tranche) in feedback.tranches.iter().enumerate() {
                    log::debug!(
                        "Compositor DMA-BUF tranche {index}: device=0x{:x}, scanout={}, sampling={}, formats={}",
                        tranche.device,
                        tranche.scanout,
                        tranche.sampling,
                        tranche.formats.len(),
                    );
                }
                self.snapshot = Some(feedback);
                true
            }
            zwp_linux_dmabuf_feedback_v1::Event::FormatTable { fd, size } => {
                self.format_table = parse_format_table(fd, size);
                false
            }
            zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } => {
                self.pending.main_device = parse_device(&device);
                false
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheTargetDevice { device } => {
                self.pending.current.device = parse_device(&device).unwrap_or(0);
                false
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheFlags { flags } => {
                self.pending.current.scanout = match flags {
                    WEnum::Value(flags) => flags.contains(TrancheFlags::Scanout),
                    WEnum::Unknown(_) => false,
                };
                self.pending.current.sampling = match flags {
                    WEnum::Value(flags) => flags.contains(TrancheFlags::Sampling),
                    WEnum::Unknown(_) => false,
                };
                false
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheFormats { indices } => {
                self.pending
                    .current
                    .formats
                    .extend(parse_format_indices(&indices));
                false
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheDone => {
                self.pending
                    .tranches
                    .push(mem::take(&mut self.pending.current));
                false
            }
            _ => false,
        }
    }
}

#[derive(Default)]
struct DmabufFeedbackProbe {
    feedback: CompositorFeedbackState,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for DmabufFeedbackProbe {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(DmabufFeedbackProbe: ignore wl_compositor::WlCompositor);
delegate_noop!(DmabufFeedbackProbe: ignore wl_surface::WlSurface);

impl Dispatch<ZwpLinuxDmabufV1, ()> for DmabufFeedbackProbe {
    fn event(
        _: &mut Self,
        _: &ZwpLinuxDmabufV1,
        _: zwp_linux_dmabuf_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for DmabufFeedbackProbe {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.feedback.handle_event(event);
    }
}

/// Query the current Wayland compositor's DMA-BUF feedback using a temporary
/// surface. Returns `None` when the compositor does not support surface
/// feedback (linux-dmabuf version below 4 or protocol absent).
pub fn query_compositor_dmabuf_formats() -> io::Result<Option<CompositorDmabufFormats>> {
    let connection = Connection::connect_to_env().map_err(io::Error::other)?;
    let (globals, mut queue) =
        registry_queue_init::<DmabufFeedbackProbe>(&connection).map_err(io::Error::other)?;
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor =
        globals.bind(&qh, 1..=6, ()).map_err(io::Error::other)?;
    let Ok(dmabuf) = globals.bind::<ZwpLinuxDmabufV1, _, _>(&qh, 4..=6, ()) else {
        return Ok(None);
    };
    let surface = compositor.create_surface(&qh, ());
    let _feedback = dmabuf.get_surface_feedback(&surface, &qh, ());
    let mut state = DmabufFeedbackProbe::default();
    queue.roundtrip(&mut state).map_err(io::Error::other)?;
    Ok(state
        .feedback
        .snapshot()
        .map(|feedback| CompositorDmabufFormats {
            preferred: feedback.preferred_formats(),
            supported: feedback.supported_formats(),
        }))
}

/// Resolve the compositor-preferred device to our GPU capability record.
pub(crate) fn preferred_capability<'a>(
    feedback: Option<&CompositorFeedback>,
    capabilities: &'a [HardwarePipelineCapabilities],
) -> Option<&'a HardwarePipelineCapabilities> {
    let device = feedback?.preferred_device()?;
    capabilities
        .iter()
        .find(|capability| match &capability.backend {
            wayland_video::HardwarePipelineBackend::VaApi { device_numbers, .. } => {
                device_numbers.contains(&device)
            }
            wayland_video::HardwarePipelineBackend::V4l2Convert { .. } => false,
        })
}

fn parse_device(device: &[u8]) -> Option<u64> {
    let bytes: [u8; 8] = device.try_into().ok()?;
    Some(u64::from_ne_bytes(bytes))
}

fn parse_format_indices(indices: &[u8]) -> Vec<u16> {
    indices
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_ne_bytes(*pair))
        .collect()
}

fn parse_format_table(fd: OwnedFd, size: u32) -> Vec<DmabufFormat> {
    let file = File::from(fd);
    // Compositors may share one memfd between feedback objects, so the
    // received fd may already be at EOF. Read from offset zero without
    // modifying the shared file description offset.
    let mut bytes = vec![0u8; (size as usize).min(1 << 20)];
    let mut filled = 0;
    while filled < bytes.len() {
        match file.read_at(&mut bytes[filled..], filled as u64) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Vec::new(),
        }
    }
    parse_format_table_bytes(&bytes[..filled])
}

fn parse_format_table_bytes(bytes: &[u8]) -> Vec<DmabufFormat> {
    bytes
        .as_chunks::<16>()
        .0
        .iter()
        .map(|entry| DmabufFormat {
            format: u32::from_ne_bytes([entry[0], entry[1], entry[2], entry[3]]),
            modifier: u64::from_ne_bytes([
                entry[8], entry[9], entry[10], entry[11], entry[12], entry[13], entry[14],
                entry[15],
            ]),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use wayland_video::{HardwarePipelineCapabilities, HardwarePlaybackConfig};

    fn device(value: u64) -> Vec<u8> {
        value.to_ne_bytes().to_vec()
    }

    fn capability(node: &str, devices: Vec<u64>, name: &str) -> HardwarePipelineCapabilities {
        HardwarePipelineCapabilities {
            device: PathBuf::from(node),
            label: Some(name.into()),
            backend: wayland_video::HardwarePipelineBackend::VaApi {
                device_numbers: devices,
                decoders: BTreeMap::new(),
                encoders: BTreeMap::new(),
                postproc: None,
            },
        }
    }

    #[test]
    fn preferred_device_prefers_sampling_tranche_then_main_device_then_first_tranche() {
        let v6 = CompositorFeedback {
            main_device: None,
            tranches: vec![
                FeedbackTranche {
                    device: 128,
                    scanout: true,
                    sampling: false,
                    formats: Vec::new(),
                },
                FeedbackTranche {
                    device: 129,
                    scanout: false,
                    sampling: true,
                    formats: Vec::new(),
                },
            ],
            format_table: Vec::new(),
        };
        assert_eq!(v6.preferred_device(), Some(129));

        let v5 = CompositorFeedback {
            main_device: Some(256),
            tranches: vec![FeedbackTranche {
                device: 129,
                scanout: true,
                sampling: false,
                formats: Vec::new(),
            }],
            format_table: Vec::new(),
        };
        assert_eq!(v5.preferred_device(), Some(256));

        let fallback = CompositorFeedback {
            main_device: None,
            tranches: vec![FeedbackTranche {
                device: 130,
                ..FeedbackTranche::default()
            }],
            format_table: Vec::new(),
        };
        assert_eq!(fallback.preferred_device(), Some(130));
    }

    #[test]
    fn preferred_formats_follow_selected_device_tranches() {
        let nv12_linear = DmabufFormat {
            format: u32::from_le_bytes(*b"NV12"),
            modifier: 0,
        };
        let ar24_tiled = DmabufFormat {
            format: u32::from_le_bytes(*b"AR24"),
            modifier: 0x0100_0000_0000_0002,
        };
        let feedback = CompositorFeedback {
            main_device: Some(1),
            tranches: vec![
                FeedbackTranche {
                    device: 2,
                    scanout: true,
                    sampling: false,
                    formats: vec![2],
                },
                FeedbackTranche {
                    device: 1,
                    scanout: true,
                    sampling: false,
                    formats: vec![1, 0, 1],
                },
            ],
            format_table: vec![nv12_linear, ar24_tiled, nv12_linear],
        };
        assert_eq!(feedback.preferred_formats(), vec![ar24_tiled, nv12_linear]);
        assert_eq!(feedback.supported_formats(), vec![nv12_linear, ar24_tiled]);

        let v6 = CompositorFeedback {
            main_device: None,
            tranches: vec![
                FeedbackTranche {
                    device: 1,
                    scanout: true,
                    sampling: false,
                    formats: vec![0],
                },
                FeedbackTranche {
                    device: 1,
                    scanout: false,
                    sampling: true,
                    formats: vec![1],
                },
            ],
            format_table: vec![nv12_linear, ar24_tiled],
        };
        assert_eq!(v6.preferred_formats(), vec![ar24_tiled]);
        assert_eq!(v6.supported_formats(), vec![nv12_linear, ar24_tiled]);
    }

    #[test]
    fn feedback_state_rebuilds_complete_snapshot_on_done() {
        let mut state = CompositorFeedbackState::default();
        state.handle_event(zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device: device(42) });
        state.handle_event(zwp_linux_dmabuf_feedback_v1::Event::TrancheTargetDevice {
            device: device(42),
        });
        state.handle_event(zwp_linux_dmabuf_feedback_v1::Event::TrancheFlags {
            flags: WEnum::Value(TrancheFlags::Scanout | TrancheFlags::Sampling),
        });
        state.handle_event(zwp_linux_dmabuf_feedback_v1::Event::TrancheFormats {
            indices: vec![0, 0],
        });
        state.handle_event(zwp_linux_dmabuf_feedback_v1::Event::TrancheFormats {
            indices: vec![1, 0, 2, 0],
        });
        state.handle_event(zwp_linux_dmabuf_feedback_v1::Event::TrancheDone);
        state.handle_event(zwp_linux_dmabuf_feedback_v1::Event::TrancheTargetDevice {
            device: device(43),
        });
        state.handle_event(zwp_linux_dmabuf_feedback_v1::Event::TrancheFlags {
            flags: WEnum::Value(TrancheFlags::Scanout),
        });
        state.handle_event(zwp_linux_dmabuf_feedback_v1::Event::TrancheFormats {
            indices: vec![3, 0],
        });
        state.handle_event(zwp_linux_dmabuf_feedback_v1::Event::TrancheDone);
        assert!(state.snapshot().is_none());
        assert!(state.handle_event(zwp_linux_dmabuf_feedback_v1::Event::Done));
        let snapshot = state.snapshot().unwrap();
        assert_eq!(snapshot.main_device, Some(42));
        assert_eq!(snapshot.tranches.len(), 2);
        assert_eq!(snapshot.tranches[0].device, 42);
        assert!(snapshot.tranches[0].scanout);
        assert!(snapshot.tranches[0].sampling);
        assert_eq!(snapshot.tranches[0].formats, vec![0, 1, 2]);
        assert_eq!(snapshot.tranches[1].device, 43);
        assert_eq!(snapshot.tranches[1].formats, vec![3]);
    }

    #[test]
    fn parses_device_and_format_table_bytes() {
        assert_eq!(
            parse_device(&device(0x1234_5678_9abc)),
            Some(0x1234_5678_9abc)
        );
        assert_eq!(parse_device(&[1, 2, 3]), None);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x3231564eu32.to_ne_bytes());
        bytes.extend_from_slice(&[0; 4]);
        bytes.extend_from_slice(&0x0100_0000_0000_0002u64.to_ne_bytes());
        assert_eq!(
            parse_format_table_bytes(&bytes),
            vec![DmabufFormat {
                format: 0x3231564e,
                modifier: 0x0100_0000_0000_0002,
            }]
        );
    }

    #[test]
    fn format_table_reads_from_start_when_fd_offset_is_at_eof() {
        use std::{
            fs::OpenOptions,
            io::{Seek, SeekFrom, Write},
        };

        let path = std::env::temp_dir().join(format!(
            "waykvmviewer-compositor-feedback-{}",
            std::process::id()
        ));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x34324241u32.to_ne_bytes());
        bytes.extend_from_slice(&[0; 4]);
        bytes.extend_from_slice(&7u64.to_ne_bytes());
        file.write_all(&bytes).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        let fd: OwnedFd = file.into();
        assert_eq!(
            parse_format_table(fd, bytes.len() as u32),
            vec![DmabufFormat {
                format: 0x34324241,
                modifier: 7,
            }]
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn resolves_preferred_capability_and_orders_auto_config() {
        let capabilities = vec![
            capability("/dev/dri/renderD128", vec![0xe200, 0xe280], "Intel"),
            capability("/dev/dri/renderD129", vec![0xe281], "NVIDIA"),
        ];
        let feedback = CompositorFeedback {
            main_device: Some(0xe281),
            tranches: Vec::new(),
            format_table: Vec::new(),
        };
        let preferred_node = preferred_capability(Some(&feedback), &capabilities)
            .unwrap()
            .device
            .clone();
        assert_eq!(preferred_node, PathBuf::from("/dev/dri/renderD129"));
        let unmatched = CompositorFeedback {
            main_device: Some(999),
            tranches: Vec::new(),
            format_table: Vec::new(),
        };
        assert!(preferred_capability(Some(&unmatched), &capabilities).is_none());
        let primary_node = CompositorFeedback {
            main_device: Some(0xe200),
            tranches: Vec::new(),
            format_table: Vec::new(),
        };
        assert_eq!(
            preferred_capability(Some(&primary_node), &capabilities)
                .unwrap()
                .device,
            PathBuf::from("/dev/dri/renderD128")
        );
        let auto = HardwarePlaybackConfig {
            selected_device: None,
            capabilities: capabilities.clone(),
            compositor_formats: None,
        };
        let ordered = auto.with_preferred_render_node(Some(&preferred_node));
        assert_eq!(
            ordered
                .capabilities
                .iter()
                .map(|capability| capability.device.as_path())
                .collect::<Vec<_>>(),
            vec![
                std::path::Path::new("/dev/dri/renderD129"),
                std::path::Path::new("/dev/dri/renderD128"),
            ]
        );
        let unchanged =
            auto.with_preferred_render_node(Some(std::path::Path::new("/dev/dri/renderD130")));
        assert_eq!(
            unchanged
                .capabilities
                .iter()
                .map(|capability| capability.device.as_path())
                .collect::<Vec<_>>(),
            vec![
                std::path::Path::new("/dev/dri/renderD128"),
                std::path::Path::new("/dev/dri/renderD129"),
            ]
        );
        let explicit = HardwarePlaybackConfig {
            selected_device: Some(PathBuf::from("/dev/dri/renderD128")),
            capabilities,
            compositor_formats: None,
        };
        let unchanged = explicit.with_preferred_render_node(Some(&preferred_node));
        assert_eq!(
            unchanged.selected_device.as_deref(),
            Some(std::path::Path::new("/dev/dri/renderD128"))
        );
        assert_eq!(
            unchanged
                .capabilities
                .iter()
                .map(|capability| capability.device.as_path())
                .collect::<Vec<_>>(),
            vec![
                std::path::Path::new("/dev/dri/renderD128"),
                std::path::Path::new("/dev/dri/renderD129"),
            ]
        );
    }
}
