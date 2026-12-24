use std::{fs, path::Path, process::Command};

use serde::Deserialize;

use super::{RuntimeError, download_artifact, helper::run_helper, io_error};
use crate::{
    domain::{runtime::LibportableRelease, target::TargetId},
    infra::ini::{IniUpdate, update_ini},
    services::http::{HttpClient, github_api_candidates},
};

const LIBPORTABLE_LATEST: &str = "https://api.github.com/repos/adonais/libportable/releases/latest";

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    size: u64,
    digest: Option<String>,
    browser_download_url: String,
}

pub async fn resolve_latest(http: &HttpClient) -> Result<LibportableRelease, RuntimeError> {
    let release = http
        .get_json_candidates::<GitHubRelease>(&github_api_candidates(LIBPORTABLE_LATEST))
        .await?;
    let asset = release
        .assets
        .into_iter()
        .find(|asset| asset.name == "portable_bin.7z")
        .ok_or(RuntimeError::MissingComponent)?;
    Ok(LibportableRelease {
        version: release.tag_name,
        artifact: download_artifact(
            asset.name,
            asset.browser_download_url,
            Some(asset.size),
            asset.digest,
        ),
    })
}

pub struct LibportablePrepareRequest<'a> {
    pub runtime_root: &'a Path,
    pub staging_program: &'a Path,
    pub final_program: &'a Path,
    pub product: TargetId,
    pub product_version: &'a str,
    pub data_dir: &'a Path,
    pub cache_dir: Option<&'a Path>,
    pub backup_dir: &'a Path,
}

pub fn prepare(request: LibportablePrepareRequest<'_>) -> Result<(), RuntimeError> {
    if !is_compatible(request.product, request.product_version) {
        return Err(RuntimeError::UnsupportedLibportableVersion {
            product: request.product.display_name().to_owned(),
            version: request.product_version.to_owned(),
        });
    }
    let portable_dll = request.runtime_root.join("portable64.dll");
    let upcheck = request.runtime_root.join("upcheck64.exe");
    let mozglue = request.staging_program.join("mozglue.dll");
    if !portable_dll.is_file() || !upcheck.is_file() || !mozglue.is_file() {
        return Err(RuntimeError::MissingComponent);
    }

    fs::create_dir_all(request.backup_dir)
        .map_err(|source| io_error(request.backup_dir, source))?;
    let backup = request.backup_dir.join("mozglue.dll.original");
    if !backup.exists() {
        fs::copy(&mozglue, &backup).map_err(|source| io_error(&backup, source))?;
    }
    let original = fs::read(&mozglue).map_err(|source| io_error(&mozglue, source))?;
    let target_dll = request.staging_program.join("portable64.dll");
    let target_helper = request.staging_program.join("upcheck64.exe");
    fs::copy(&portable_dll, &target_dll).map_err(|source| io_error(&target_dll, source))?;
    fs::copy(&upcheck, &target_helper).map_err(|source| io_error(&target_helper, source))?;

    let helper_result = run_helper(
        Command::new(&target_helper)
            .arg("-dll")
            .current_dir(request.staging_program),
    );
    if let Err(error) = helper_result {
        let _ = fs::write(&mozglue, original);
        return Err(error);
    }
    if !super::pe_imports_dll(&mozglue, "portable64.dll")
        .map_err(|source| io_error(&mozglue, source))?
    {
        let _ = fs::write(&mozglue, original);
        return Err(RuntimeError::InjectionVerification(mozglue));
    }

    let final_helper = request.staging_program.join("upcheck.exe");
    fs::rename(&target_helper, &final_helper).map_err(|source| io_error(&final_helper, source))?;
    write_portable_ini(
        request.staging_program,
        request.final_program,
        request.data_dir,
        request.cache_dir,
    )?;
    if !mozglue.is_file()
        || !target_dll.is_file()
        || !final_helper.is_file()
        || !request.staging_program.join("portable.ini").is_file()
    {
        return Err(RuntimeError::MissingComponent);
    }
    Ok(())
}

pub fn is_compatible(product: TargetId, version: &str) -> bool {
    let version = version.trim_start_matches('v');
    if matches!(product, TargetId::Firefox | TargetId::LibreWolf) {
        return version
            .split(['.', '-'])
            .next()
            .filter(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|part| part.parse::<u64>().ok())
            .is_some_and(|major| major >= 115);
    }

    let mut parts = version.split(['.', '-']);
    let major = parts
        .next()
        .filter(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|part| part.parse::<u64>().ok());
    let minor = parts.next().and_then(|part| {
        let digits = part
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>();
        (!digits.is_empty())
            .then(|| digits.parse::<u64>().ok())
            .flatten()
    });
    match product {
        TargetId::Floorp => major.is_some_and(|major| major >= 12),
        TargetId::Zen => major == Some(1) && minor.is_some_and(|minor| minor >= 23),
        _ => false,
    }
}

pub(crate) fn write_portable_ini(
    program_dir: &Path,
    final_program_dir: &Path,
    data_dir: &Path,
    cache_dir: Option<&Path>,
) -> Result<(), RuntimeError> {
    let ini_path = program_dir.join("portable.ini");
    let template = if ini_path.is_file() {
        fs::read_to_string(&ini_path).map_err(|source| io_error(&ini_path, source))?
    } else {
        "[General]\r\nPortable=1\r\nUpdate=0\r\n\r\n[Env]\r\nTmpDataPath=\r\n".to_owned()
    };
    let data_path = super::portable_relative_path(final_program_dir, data_dir)
        .unwrap_or_else(|| data_dir.display().to_string());
    let cache_path = cache_dir.map(|path| {
        super::portable_relative_path(final_program_dir, path)
            .unwrap_or_else(|| path.display().to_string())
    });
    let updated = update_ini(
        &template,
        &[
            IniUpdate {
                section: "general",
                key: "Portable",
                value: "1",
            },
            IniUpdate {
                section: "general",
                key: "PortableDataPath",
                value: &data_path,
            },
            IniUpdate {
                section: "general",
                key: "Update",
                value: "0",
            },
            IniUpdate {
                section: "env",
                key: "TmpDataPath",
                value: cache_path.as_deref().unwrap_or_default(),
            },
        ],
    );
    fs::write(&ini_path, updated).map_err(|source| io_error(&ini_path, source))
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use tempfile::tempdir;

    use super::{
        LibportablePrepareRequest, RuntimeError, is_compatible, prepare, write_portable_ini,
    };
    use crate::domain::target::TargetId;

    #[test]
    fn libportable_version_gate_is_target_specific() {
        assert!(is_compatible(TargetId::Firefox, "158.0.1"));
        assert!(is_compatible(TargetId::Firefox, "159.0"));
        assert!(is_compatible(TargetId::Firefox, "160.0b2"));
        assert!(is_compatible(TargetId::Floorp, "12.20.2"));
        assert!(is_compatible(TargetId::LibreWolf, "158.0.1"));
        assert!(is_compatible(TargetId::Zen, "1.23.4b"));
        assert!(is_compatible(TargetId::Zen, "1.24b"));
        assert!(is_compatible(TargetId::Floorp, "13.0"));
        assert!(!is_compatible(TargetId::Floorp, "11.99.0"));
        assert!(is_compatible(TargetId::Firefox, "161.0a1"));
        assert!(is_compatible(TargetId::LibreWolf, "159.0"));
        assert!(is_compatible(TargetId::LibreWolf, "162.0.1-1"));
        assert!(!is_compatible(TargetId::Zen, "159.0"));
        assert!(!is_compatible(TargetId::Chrome, "158.0.1"));
    }

    #[test]
    fn firefox_and_librewolf_have_a_minimum_major_but_no_upper_bound() {
        for target in [TargetId::Firefox, TargetId::LibreWolf] {
            for version in ["115.0", "162.0.1", "250.0.1", "v162.0.1"] {
                assert!(is_compatible(target, version), "{target:?} {version}");
            }
            assert!(!is_compatible(target, "114.0"), "{target:?}");
        }
    }

    #[test]
    fn firefox_and_librewolf_reject_invalid_major_components() {
        for target in [TargetId::Firefox, TargetId::LibreWolf] {
            for version in ["unknown", "unknown.162", ".162", "+162.0", "unknown.160"] {
                assert!(!is_compatible(target, version), "{target:?} {version}");
            }
        }
    }

    #[test]
    fn floorp_accepts_supported_minimum_and_future_versions_without_upper_bound() {
        for version in ["12.0.0", "14.99.0", "15.0.0", "250.1.0"] {
            assert!(is_compatible(TargetId::Floorp, version), "{version}");
        }
        assert!(!is_compatible(TargetId::Floorp, "11.99.0"));
    }

    #[test]
    fn zen_accepts_future_one_series_versions_but_rejects_older_or_new_major() {
        for version in ["1.23.0", "1.24b", "1.40.0", "1.41.0", "1.99.0"] {
            assert!(is_compatible(TargetId::Zen, version), "{version}");
        }
        assert!(!is_compatible(TargetId::Zen, "1.22.9"));
        assert!(!is_compatible(TargetId::Zen, "2.0.0"));
    }

    #[test]
    fn floorp_and_zen_reject_invalid_version_components() {
        for target in [TargetId::Floorp, TargetId::Zen] {
            for version in ["unknown", "unknown.160", ".23", "+1.24", "12junk"] {
                assert!(!is_compatible(target, version), "{target:?} {version}");
            }
        }
    }

    #[test]
    fn eligible_version_does_not_skip_required_runtime_files() {
        let directory = tempdir().unwrap();
        let root = directory.path();
        for product in [TargetId::Firefox, TargetId::LibreWolf] {
            let result = prepare(LibportablePrepareRequest {
                runtime_root: root,
                staging_program: root,
                final_program: root,
                product,
                product_version: "162.0.1",
                data_dir: &root.join("Profiles"),
                cache_dir: None,
                backup_dir: &root.join("backups"),
            });
            assert!(
                matches!(result, Err(RuntimeError::MissingComponent)),
                "{product:?}: {result:?}"
            );
        }
    }

    #[test]
    fn portable_ini_blank_cache_follows_portable_data_path() {
        let directory = tempdir().unwrap();
        let program = directory.path().join("App");
        fs::create_dir_all(&program).unwrap();
        write_portable_ini(&program, &program, &directory.path().join("Profiles"), None).unwrap();

        let ini = fs::read_to_string(program.join("portable.ini")).unwrap();
        assert!(ini.contains(r"PortableDataPath=..\Profiles"));
        assert!(ini.lines().any(|line| line.trim() == "TmpDataPath="));
        assert!(!ini.contains(r"\Cache"));
    }

    #[test]
    fn portable_ini_custom_cache_uses_explicit_temporary_data_root() {
        let directory = tempdir().unwrap();
        let program = directory.path().join("App");
        fs::create_dir_all(&program).unwrap();
        write_portable_ini(
            &program,
            &program,
            &directory.path().join("Profiles"),
            Some(&directory.path().join("Cache")),
        )
        .unwrap();

        let ini = fs::read_to_string(program.join("portable.ini")).unwrap();
        assert!(ini.contains(r"TmpDataPath=..\Cache"));
    }

    #[test]
    fn portable_ini_paths_are_relative_to_the_final_program() {
        let directory = tempdir().unwrap();
        write_portable_ini(
            directory.path(),
            Path::new(r"D:\Browsers\Zen\App\core"),
            Path::new(r"D:\Browsers\Zen\Profiles"),
            None,
        )
        .unwrap();

        let ini = fs::read_to_string(directory.path().join("portable.ini")).unwrap();
        assert!(ini.contains(r"PortableDataPath=..\..\Profiles"));
        assert!(ini.lines().any(|line| line.trim() == "TmpDataPath="));
    }

    #[test]
    fn portable_ini_uses_relative_path_across_browser_branches_on_same_volume() {
        let directory = tempdir().unwrap();
        write_portable_ini(
            directory.path(),
            Path::new(r"D:\Browsers\Firefox\App"),
            Path::new(r"D:\Shared\Firefox Profiles"),
            None,
        )
        .unwrap();

        let ini = fs::read_to_string(directory.path().join("portable.ini")).unwrap();
        assert!(ini.contains(r"PortableDataPath=..\..\..\Shared\Firefox Profiles"));
    }
}
