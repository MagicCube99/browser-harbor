//! Isolated DX12/FXC compatibility experiment; guest acceptance is still required.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

use eframe::egui_wgpu::{SurfaceErrorAction, WgpuSetupExisting};
use thiserror::Error;
use wgpu::{Backends, CurrentSurfaceTexture, DeviceType, Dx12Compiler};

use crate::app::presentation_health::SurfaceStatus;

#[derive(Debug, Error)]
pub enum GraphicsError {
    #[error("could not initialize the graphics executor: {0}")]
    Executor(#[source] std::io::Error),
    #[error("no usable Direct3D 12 device (hardware/WARP): {attempts}")]
    Unavailable { attempts: String },
}

pub fn prepare(force_software: bool) -> Result<WgpuSetupExisting, GraphicsError> {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(GraphicsError::Executor)?
        .block_on(prepare_async(force_software))
}

async fn prepare_async(force_software: bool) -> Result<WgpuSetupExisting, GraphicsError> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = Backends::DX12;
    descriptor.backend_options.dx12.shader_compiler = Dx12Compiler::Fxc;
    let instance = wgpu::Instance::new(descriptor);
    let adapters = instance.enumerate_adapters(Backends::DX12).await;
    let device_types: Vec<_> = adapters.iter().map(|a| a.get_info().device_type).collect();
    let mut attempts = Vec::new();
    for index in adapter_order(&device_types, force_software) {
        let adapter = &adapters[index];
        let info = adapter.get_info();
        eprintln!("Trying DX12/FXC: {} ({:?})", info.name, info.device_type);
        let device_descriptor = wgpu::DeviceDescriptor {
            label: Some("Browser Harbor compatibility device"),
            required_limits: wgpu::Limits {
                max_texture_dimension_2d: 8192,
                ..Default::default()
            },
            ..Default::default()
        };
        match adapter.request_device(&device_descriptor).await {
            Ok((device, queue)) => {
                eprintln!("Selected DX12/FXC: {} ({:?})", info.name, info.device_type);
                // shortcut: surface/presentation failures are reported by eframe; retrying them needs guest evidence.
                return Ok(WgpuSetupExisting {
                    instance,
                    adapter: adapter.clone(),
                    device,
                    queue,
                });
            }
            Err(error) => {
                eprintln!("DX12 device failed: {}: {error}", info.name);
                attempts.push(format!("{}: {error}", info.name));
            }
        }
    }
    Err(GraphicsError::Unavailable {
        attempts: if attempts.is_empty() {
            if force_software {
                "no DX12 CPU adapter was found (--warp)".to_owned()
            } else {
                "no DX12 adapter was found".to_owned()
            }
        } else {
            attempts.join("; ")
        },
    })
}

fn adapter_order(device_types: &[DeviceType], force_software: bool) -> Vec<usize> {
    let mut order: Vec<_> = (0..device_types.len())
        .filter(|&i| !force_software || device_types[i] == DeviceType::Cpu)
        .collect();
    order.sort_by_key(|&i| device_types[i] == DeviceType::Cpu);
    order
}

const STATUS_SUBOPTIMAL: u8 = 1;
const STATUS_TIMEOUT: u8 = 2;
const STATUS_OCCLUDED: u8 = 3;
const STATUS_OUTDATED: u8 = 4;
const STATUS_LOST: u8 = 5;
const STATUS_VALIDATION: u8 = 6;

/// Thread-safe recorder shared between the trial window, eframe's surface-status hook and the
/// wgpu device callbacks. Callbacks only update atomics, so they never block on or deadlock
/// the UI thread. The trial UI thread drains these observations into
/// [`crate::app::presentation_health::PresentationHealth`].
#[derive(Debug, Clone)]
pub struct TrialHealthRecorder {
    inner: Arc<TrialHealthInner>,
}

#[derive(Debug)]
struct TrialHealthInner {
    surface_events: AtomicU64,
    last_surface_status: AtomicU8,
    device_lost: AtomicBool,
    uncaptured_error: AtomicBool,
}

impl Default for TrialHealthRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl TrialHealthRecorder {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(TrialHealthInner {
                surface_events: AtomicU64::new(0),
                last_surface_status: AtomicU8::new(0),
                device_lost: AtomicBool::new(false),
                uncaptured_error: AtomicBool::new(false),
            }),
        }
    }

    /// Total count of non-`Success` surface results observed. Monotonic.
    pub fn surface_event_count(&self) -> u64 {
        self.inner.surface_events.load(Ordering::Acquire)
    }

    /// Most recent non-`Success` surface status, or `Timeout` when none was recorded yet.
    pub fn last_surface_status(&self) -> SurfaceStatus {
        decode_status(self.inner.last_surface_status.load(Ordering::Acquire))
            .unwrap_or(SurfaceStatus::Timeout)
    }

    pub fn device_lost(&self) -> bool {
        self.inner.device_lost.load(Ordering::Acquire)
    }

    pub fn uncaptured_error(&self) -> bool {
        self.inner.uncaptured_error.load(Ordering::Acquire)
    }

    /// `WgpuConfiguration::on_surface_status` wrapper. Records every non-`Success` status and
    /// returns the exact default action eframe uses:
    /// `Outdated -> Reconfigure`, `Lost -> RecreateSurface`, all others `SkipFrame`.
    pub fn on_surface_status(&self, status: &CurrentSurfaceTexture) -> SurfaceErrorAction {
        let recorded = classify_surface_status(status);
        if let Some(recorded) = recorded {
            self.inner
                .last_surface_status
                .store(encode_status(recorded), Ordering::Release);
            self.inner.surface_events.fetch_add(1, Ordering::AcqRel);
        }
        default_surface_action(recorded.unwrap_or(SurfaceStatus::Timeout))
    }

    /// Registers device-lost and uncaptured-error recorders on the public wgpu device.
    pub fn register_device_callbacks(&self, device: &wgpu::Device) {
        let lost = self.clone();
        device.set_device_lost_callback(move |_reason, _message| {
            lost.inner.device_lost.store(true, Ordering::Release);
        });
        let error = self.clone();
        device.on_uncaptured_error(Arc::new(move |_error| {
            error.inner.uncaptured_error.store(true, Ordering::Release);
        }));
    }
}

fn classify_surface_status(status: &CurrentSurfaceTexture) -> Option<SurfaceStatus> {
    match status {
        CurrentSurfaceTexture::Success(_) => None,
        CurrentSurfaceTexture::Suboptimal(_) => Some(SurfaceStatus::Suboptimal),
        CurrentSurfaceTexture::Timeout => Some(SurfaceStatus::Timeout),
        CurrentSurfaceTexture::Occluded => Some(SurfaceStatus::Occluded),
        CurrentSurfaceTexture::Outdated => Some(SurfaceStatus::Outdated),
        CurrentSurfaceTexture::Lost => Some(SurfaceStatus::Lost),
        CurrentSurfaceTexture::Validation => Some(SurfaceStatus::Validation),
    }
}

fn default_surface_action(status: SurfaceStatus) -> SurfaceErrorAction {
    match status {
        SurfaceStatus::Outdated => SurfaceErrorAction::Reconfigure,
        SurfaceStatus::Lost => SurfaceErrorAction::RecreateSurface,
        SurfaceStatus::Suboptimal
        | SurfaceStatus::Timeout
        | SurfaceStatus::Occluded
        | SurfaceStatus::Validation => SurfaceErrorAction::SkipFrame,
    }
}

fn encode_status(status: SurfaceStatus) -> u8 {
    match status {
        SurfaceStatus::Suboptimal => STATUS_SUBOPTIMAL,
        SurfaceStatus::Timeout => STATUS_TIMEOUT,
        SurfaceStatus::Occluded => STATUS_OCCLUDED,
        SurfaceStatus::Outdated => STATUS_OUTDATED,
        SurfaceStatus::Lost => STATUS_LOST,
        SurfaceStatus::Validation => STATUS_VALIDATION,
    }
}

fn decode_status(code: u8) -> Option<SurfaceStatus> {
    match code {
        STATUS_SUBOPTIMAL => Some(SurfaceStatus::Suboptimal),
        STATUS_TIMEOUT => Some(SurfaceStatus::Timeout),
        STATUS_OCCLUDED => Some(SurfaceStatus::Occluded),
        STATUS_OUTDATED => Some(SurfaceStatus::Outdated),
        STATUS_LOST => Some(SurfaceStatus::Lost),
        STATUS_VALIDATION => Some(SurfaceStatus::Validation),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trial_surface_status_actions_match_eframe_defaults() {
        assert!(matches!(
            default_surface_action(SurfaceStatus::Outdated),
            SurfaceErrorAction::Reconfigure
        ));
        assert!(matches!(
            default_surface_action(SurfaceStatus::Lost),
            SurfaceErrorAction::RecreateSurface
        ));
        for status in [
            SurfaceStatus::Suboptimal,
            SurfaceStatus::Timeout,
            SurfaceStatus::Occluded,
            SurfaceStatus::Validation,
        ] {
            assert!(matches!(
                default_surface_action(status),
                SurfaceErrorAction::SkipFrame
            ));
        }
    }

    #[test]
    fn trial_surface_recorder_counts_every_non_success_status_without_blocking() {
        let recorder = TrialHealthRecorder::new();
        assert_eq!(recorder.surface_event_count(), 0);
        let shared = recorder.clone();

        let action = recorder.on_surface_status(&CurrentSurfaceTexture::Timeout);
        assert!(matches!(action, SurfaceErrorAction::SkipFrame));
        assert_eq!(shared.surface_event_count(), 1);
        assert_eq!(shared.last_surface_status(), SurfaceStatus::Timeout);

        let action = recorder.on_surface_status(&CurrentSurfaceTexture::Outdated);
        assert!(matches!(action, SurfaceErrorAction::Reconfigure));
        assert_eq!(shared.surface_event_count(), 2);
        assert_eq!(shared.last_surface_status(), SurfaceStatus::Outdated);

        let action = recorder.on_surface_status(&CurrentSurfaceTexture::Lost);
        assert!(matches!(action, SurfaceErrorAction::RecreateSurface));
        assert_eq!(shared.surface_event_count(), 3);
        assert_eq!(shared.last_surface_status(), SurfaceStatus::Lost);

        for status in [
            &CurrentSurfaceTexture::Occluded,
            &CurrentSurfaceTexture::Validation,
        ] {
            let action = recorder.on_surface_status(status);
            assert!(matches!(action, SurfaceErrorAction::SkipFrame));
        }
        assert_eq!(shared.surface_event_count(), 5);
        assert_eq!(shared.last_surface_status(), SurfaceStatus::Validation);
        assert!(!shared.device_lost());
        assert!(!shared.uncaptured_error());

        for status in [
            SurfaceStatus::Suboptimal,
            SurfaceStatus::Timeout,
            SurfaceStatus::Occluded,
            SurfaceStatus::Outdated,
            SurfaceStatus::Lost,
            SurfaceStatus::Validation,
        ] {
            assert_eq!(decode_status(encode_status(status)), Some(status));
        }
    }

    #[test]
    fn hardware_is_tried_before_cpu_regardless_of_enumeration_order() {
        assert_eq!(
            adapter_order(
                &[
                    DeviceType::Cpu,
                    DeviceType::IntegratedGpu,
                    DeviceType::DiscreteGpu
                ],
                false
            ),
            vec![1, 2, 0]
        );
    }

    #[test]
    fn warp_mode_never_selects_a_hardware_device() {
        assert_eq!(
            adapter_order(
                &[
                    DeviceType::DiscreteGpu,
                    DeviceType::Cpu,
                    DeviceType::VirtualGpu
                ],
                true
            ),
            vec![1]
        );
        assert!(adapter_order(&[DeviceType::IntegratedGpu], true).is_empty());
        assert!(adapter_order(&[], false).is_empty());
    }

    #[test]
    #[ignore = "requires a real DX12 hardware device or WARP; explicitly run on the test machine"]
    fn dx12_can_create_egui_shader_pipeline() {
        check_pipeline(false);
    }

    #[test]
    #[ignore = "requires a real DX12 CPU/WARP device; explicitly run on the test machine"]
    fn warp_can_create_egui_shader_pipeline() {
        check_pipeline(true);
    }

    fn check_pipeline(force_software: bool) {
        let setup = prepare(force_software).expect("DX12 device");
        if force_software {
            assert_eq!(setup.adapter.get_info().device_type, DeviceType::Cpu);
        }
        let scope = setup.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let _renderer = eframe::egui_wgpu::Renderer::new(
            &setup.device,
            wgpu::TextureFormat::Bgra8Unorm,
            Default::default(),
        );
        let error = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(scope.pop());
        assert!(error.is_none(), "egui pipeline validation: {error:?}");
    }
}
