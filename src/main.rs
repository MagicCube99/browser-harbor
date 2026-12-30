#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::{ffi::OsString, path::PathBuf};

use browser_harbor::{
    app::AppState,
    config::ConfigStore,
    domain::settings::Settings,
    graphics,
    infra::{
        storage,
        windows::{
            app_update::{self, NormalStartup, StartupRoute},
            single_instance::{SingleInstance, focus_window, show_error},
            window_position::{centered_window_position, visible_window_position},
        },
    },
    ui::{self, BrowserHarborApp},
};

fn main() -> eframe::Result {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match app_update::classify_startup_arguments(args.iter().cloned()) {
        Ok(StartupRoute::Normal) => {}
        Ok(StartupRoute::Helper) => {
            let code = app_update::run_helper_entry(args);
            if code != 0 {
                std::process::exit(i32::from(code));
            }
            return Ok(());
        }
        Ok(StartupRoute::Trial) => {
            let code = ui::trial::run_trial_mode(args);
            if code != 0 {
                std::process::exit(i32::from(code));
            }
            return Ok(());
        }
        Err(_) => std::process::exit(1),
    }
    run().inspect_err(|error| {
        show_error(
            ui::APP_TITLE,
            &format!(
                "Browser Harbor 无法启动。\n无法初始化窗口或图形设备；请保留以下错误信息。\n\nBrowser Harbor could not start.\nWindow or graphics initialization failed. Please keep the error below.\n\n{error}"
            ),
        );
    })
}

fn run() -> eframe::Result {
    // The normal-startup gate runs before the single-instance guard, graphics or any
    // configuration read/write. Only unknown update state is fatal; an unsupported or
    // read-only location starts normally with manual release links only.
    let (occupancy, startup_notice) = match app_update::prepare_normal_startup() {
        NormalStartup::Occupied(occupancy) => (Some(*occupancy), None),
        NormalStartup::OccupiedWithNotice(occupancy, notice) => (Some(*occupancy), Some(notice)),
        NormalStartup::UpdateUnavailable => (None, None),
        NormalStartup::FocusExisting => {
            focus_window(ui::APP_TITLE);
            return Ok(());
        }
        NormalStartup::RecoveryRequired(notice) => {
            show_error(ui::APP_TITLE, &notice.message());
            return Ok(());
        }
        NormalStartup::UpdateInProgress(notice) => {
            show_error(ui::APP_TITLE, &notice.message());
            return Ok(());
        }
    };
    let _single_instance = match SingleInstance::acquire(ui::SINGLE_INSTANCE_NAME) {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            focus_window(ui::APP_TITLE);
            return Ok(());
        }
        Err(error) => {
            show_error(
                ui::APP_TITLE,
                &format!("无法创建单实例保护，程序不会启动。\n\n{error}"),
            );
            return Ok(());
        }
    };
    let graphics = graphics::prepare(std::env::args_os().any(|arg| arg == "--warp"))
        .map_err(|error| eframe::Error::AppCreation(Box::new(error)))?;
    let executable =
        std::env::current_exe().unwrap_or_else(|_| PathBuf::from("browser-harbor.exe"));
    let app_storage = storage::resolve(&executable, std::env::var_os("LOCALAPPDATA").as_deref());
    let migration_error = storage::migrate_legacy(&app_storage)
        .err()
        .map(|error| format!("迁移旧配置失败：{error}"));
    let store = ConfigStore::new(app_storage.config_path);
    let (settings, load_error) = match store.load() {
        Ok(settings) => (settings, None),
        Err(error) => (Settings::default(), Some(error.to_string())),
    };
    let compact_error = load_error
        .is_none()
        .then(|| store.compact_if_needed(&settings).err())
        .flatten()
        .map(|error| format!("整理旧配置失败：{error}"));
    let startup_error = migration_error.or(load_error).or(compact_error);
    let initial_theme = settings.theme;
    let initial_position = settings
        .window_position
        .map(|position| visible_window_position(position, [560, 420]))
        .unwrap_or_else(|| centered_window_position([560.0, 420.0]));
    let tool_root = executable
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .to_path_buf();
    let state = AppState::with_config_paths(
        settings,
        store,
        tool_root,
        app_storage.user_config_path,
        app_storage.portable_config_path,
    );
    let app = match (startup_error, startup_notice) {
        (Some(error), _) => {
            BrowserHarborApp::with_startup_error_and_occupancy(state, error, occupancy)
        }
        (None, Some(notice)) => {
            BrowserHarborApp::with_startup_notice_and_occupancy(state, notice, occupancy)
        }
        (None, None) => BrowserHarborApp::with_startup_occupancy(state, occupancy),
    };

    let mut options = ui::app_native_options(initial_position);
    options.wgpu_options.wgpu_setup = graphics.into();
    eframe::run_native(
        ui::APP_TITLE,
        options,
        Box::new(move |cc| {
            ui::configure_context(&cc.egui_ctx, initial_theme);
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use browser_harbor::domain::settings::WindowPosition;
    use browser_harbor::infra::windows::app_update::{StartupRoute, classify_startup_arguments};
    use browser_harbor::ui::app_native_options;
    use eframe::egui::{pos2, vec2};

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn bootstrap_marker_routes_only_exact_helper_or_trial_slot_lists() {
        let marker = "--browser-harbor-update-bootstrap-v1";
        let helper = [marker, "1", "2", "3", "4", "5", "6", "7", "8"];
        let trial = [marker, "1", "2", "3", "4", "5", "6"];
        assert!(matches!(
            classify_startup_arguments(args(&helper)),
            Ok(StartupRoute::Helper)
        ));
        assert!(matches!(
            classify_startup_arguments(args(&trial)),
            Ok(StartupRoute::Trial)
        ));
    }

    #[test]
    fn malformed_reserved_bootstrap_arguments_fail_closed() {
        let marker = "--browser-harbor-update-bootstrap-v1";
        let seven = [marker, "1", "2", "3", "4", "5", "6", "7"];
        let nine = [marker, "1", "2", "3", "4", "5", "6", "7", "8", "9"];
        let duplicate = [marker, "1", "1", "3", "4", "5", "6"];
        let zero = [marker, "0", "2", "3", "4", "5", "6"];
        let leading_zero = [marker, "01", "2", "3", "4", "5", "6"];
        let non_decimal = [marker, "1", "2", "3", "4", "5", "x"];
        for invalid in [
            &seven[..],
            &nine[..],
            &duplicate[..],
            &zero[..],
            &leading_zero[..],
            &non_decimal[..],
        ] {
            assert!(
                classify_startup_arguments(args(invalid)).is_err(),
                "{invalid:?} must fail closed"
            );
        }
        // Reserved prefix or marker in a non-first position never falls back to a normal start.
        assert!(classify_startup_arguments(args(&["--warp", marker])).is_err());
        assert!(
            classify_startup_arguments(args(&["--browser-harbor-update-bootstrap-v2"])).is_err()
        );
        assert!(classify_startup_arguments(args(&[marker])).is_err());
    }

    #[test]
    fn normal_arguments_remain_normal_startup() {
        assert!(matches!(
            classify_startup_arguments(args(&[])),
            Ok(StartupRoute::Normal)
        ));
        assert!(matches!(
            classify_startup_arguments(args(&["--warp"])),
            Ok(StartupRoute::Normal)
        ));
        assert!(matches!(
            classify_startup_arguments(args(&["--some-other-flag"])),
            Ok(StartupRoute::Normal)
        ));
    }

    #[test]
    fn window_defaults_are_compact_and_fixed() {
        let options = app_native_options(WindowPosition { x: 120, y: 80 });

        assert_eq!(options.viewport.inner_size, Some(vec2(560.0, 420.0)));
        assert_eq!(options.viewport.min_inner_size, Some(vec2(560.0, 420.0)));
        assert_eq!(options.viewport.resizable, Some(false));
        assert_eq!(options.viewport.maximize_button, Some(false));
        let icon = options.viewport.icon.expect("application icon");
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
        let (pixels, _) = icon.rgba.as_chunks::<4>();
        assert!(pixels.iter().any(|pixel| pixel[3] > 0));
        assert!(pixels.iter().any(|pixel| pixel[3] == 0));
    }

    #[test]
    fn window_uses_provided_position() {
        let options = app_native_options(WindowPosition { x: 120, y: 80 });

        assert_eq!(options.viewport.position, Some(pos2(120.0, 80.0)));
    }

    #[test]
    fn compatibility_window_does_not_request_opengl() {
        let options = app_native_options(WindowPosition { x: 120, y: 80 });

        assert_eq!(format!("{:?}", options.renderer), "Wgpu");
    }

    #[test]
    fn unresolved_update_message_names_the_blocked_path_in_both_languages() {
        let path = std::path::PathBuf::from(r"C:\Tools\.browser-harbor-update-test");
        let notice = match browser_harbor::infra::windows::app_update::classify_normal_startup(Err(
            browser_harbor::infra::windows::app_update::WinUpdateError::InvalidState {
                path: path.clone(),
            },
        )) {
            NormalStartup::RecoveryRequired(notice) => notice,
            other => panic!("expected recovery notice, got {other:?}"),
        };
        let message = notice.message();
        assert!(message.contains("无法验证"));
        assert!(message.contains("unverifiable"));
        assert!(message.contains(&path.display().to_string()));
    }
}
