use std::{
    fs::{self, File, OpenOptions},
    future::Future,
    io::{Seek, Write},
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use reqwest::{Client, Response, StatusCode, Url, header, redirect};
use sha2::{Digest, Sha256};
use tokio::time::{Instant, timeout_at};

use crate::{
    infra::windows::file_move::move_file_without_replace,
    services::http::{transport_error, wait_for_cancellation},
};

use super::{
    AppUpdateError, StagingArea,
    protocol::{MAX_FEED_BYTES, VerifiedCandidate},
};

const REPO: &str = "/MagicCube99/browser-harbor";
const FEED: &str = "/app-update-live/assets/app-update.json";
const ASSET_BUDGET: Duration = Duration::from_secs(120);
const ASSET_IDLE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy)]
enum RouteKind {
    GitHubFeed,
    GiteeFeed,
    GitHubAsset,
    GiteeAsset,
    #[cfg(test)]
    Loopback,
}

#[derive(Debug)]
struct Route {
    initial: Url,
    kind: RouteKind,
}

impl Route {
    fn official(url: &str, kind: RouteKind) -> Result<Self, AppUpdateError> {
        Ok(Self {
            initial: Url::parse(url).map_err(|_| AppUpdateError::Route)?,
            kind,
        })
    }

    fn permits(&self, previous: &[Url], to: &Url) -> bool {
        let [initial, rest @ ..] = previous else {
            return false;
        };
        if initial != &self.initial || !Self::is_https_endpoint(to) {
            return false;
        }
        match (self.kind, rest) {
            (RouteKind::GiteeFeed, []) => {
                to.host_str() == Some("raw.giteeusercontent.com")
                    && to.path() == self.initial.path()
                    && to.query().is_none()
            }
            (RouteKind::GitHubAsset, []) => {
                // This CDN uses opaque release/asset IDs, not tag paths. Limit the
                // single hop to its exact release route and the canonical filename
                // in the response-disposition parameter. Bytes are still verified.
                let variant = to.path().strip_prefix("/github-production-release-asset/");
                let path_ok =
                    variant
                        .and_then(|path| path.split_once('/'))
                        .is_some_and(|(repo, id)| {
                            !repo.is_empty()
                                && repo.bytes().all(|byte| byte.is_ascii_digit())
                                && id.len() == 36
                                && id.bytes().enumerate().all(|(index, byte)| {
                                    if [8, 13, 18, 23].contains(&index) {
                                        byte == b'-'
                                    } else {
                                        byte.is_ascii_hexdigit()
                                    }
                                })
                        });
                let asset = self.asset_name();
                let disposition = format!("attachment; filename={asset}");
                let mut found = to
                    .query_pairs()
                    .filter(|(key, _)| key == "response-content-disposition");
                to.host_str() == Some("release-assets.githubusercontent.com")
                    && path_ok
                    && !asset.is_empty()
                    && found.next().is_some_and(|(_, value)| value == disposition)
                    && found.next().is_none()
            }
            (RouteKind::GiteeAsset, []) => self.gitee_attachment(to),
            (RouteKind::GiteeAsset, [attachment]) => {
                self.gitee_attachment(attachment) && self.gitee_cdn(to)
            }
            _ => false,
        }
    }

    fn is_https_endpoint(url: &Url) -> bool {
        url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
    }

    fn gitee_attachment(&self, url: &Url) -> bool {
        Self::is_https_endpoint(url)
            && url.host_str() == Some("gitee.com")
            && url.query().is_none()
            && url
                .path()
                .strip_prefix(REPO)
                .and_then(|path| path.strip_prefix("/attach_files/"))
                .and_then(|path| path.split_once("/download/"))
                .is_some_and(|(id, name)| decimal(id) && name == self.asset_name())
    }

    fn gitee_cdn(&self, url: &Url) -> bool {
        let name = self.asset_name();
        let lower_name = name.to_ascii_lowercase();
        if url.host_str() != Some("foruda.gitee.com")
            || !url
                .path()
                .strip_prefix("/attach_file/")
                .and_then(|path| path.split_once('/'))
                .is_some_and(|(id, file)| decimal(id) && file == lower_name)
        {
            return false;
        }
        let Some(query) = url.query() else {
            return false;
        };
        // Bound the opaque token without assuming its encoding or lifetime.
        let (mut token, mut ts, mut attname) = (false, false, false);
        for param in query.split('&') {
            let Some((key, value)) = param.split_once('=') else {
                return false;
            };
            match key {
                "token" if !token && !value.is_empty() && value.len() <= 2048 => token = true,
                "ts" if !ts && decimal(value) => ts = true,
                "attname" if !attname && value == name => attname = true,
                _ => return false,
            }
        }
        token && ts && attname
    }

    fn asset_name(&self) -> &str {
        self.initial.path().rsplit('/').next().unwrap_or_default()
    }

    fn complete(&self, previous: &[Url]) -> bool {
        !matches!(self.kind, RouteKind::GiteeAsset) || previous.len() == 2
    }
}

fn decimal(value: &str) -> bool {
    !value.is_empty() && value.len() <= 20 && value.bytes().all(|byte| byte.is_ascii_digit())
}

#[derive(Debug)]
pub(super) struct Transport {
    #[cfg(test)]
    fixture: Option<Fixture>,
    feed_budget: Duration,
}

#[cfg(test)]
#[derive(Debug)]
struct Fixture {
    feeds: [Url; 2],
    assets: Vec<Url>,
    asset_idle_timeout: Duration,
}

impl Transport {
    pub(super) fn official() -> Self {
        Self {
            #[cfg(test)]
            fixture: None,
            feed_budget: Duration::from_secs(10),
        }
    }

    #[cfg(test)]
    pub(super) fn fixture(
        feeds: [Url; 2],
        assets: Vec<Url>,
        feed_budget: Duration,
    ) -> Result<Self, AppUpdateError> {
        if feeds.iter().chain(&assets).any(|url| {
            url.scheme() != "http"
                || url.host_str() != Some("127.0.0.1")
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
        }) {
            return Err(AppUpdateError::Route);
        }
        Ok(Self {
            fixture: Some(Fixture {
                feeds,
                assets,
                asset_idle_timeout: ASSET_IDLE_TIMEOUT,
            }),
            feed_budget,
        })
    }

    fn asset_idle_timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some(fixture) = &self.fixture {
            return fixture.asset_idle_timeout;
        }
        ASSET_IDLE_TIMEOUT
    }

    fn feed_routes(&self) -> Result<[Route; 2], AppUpdateError> {
        #[cfg(test)]
        if let Some(fixture) = &self.fixture {
            return Ok(fixture.feeds.clone().map(|initial| Route {
                initial,
                kind: RouteKind::Loopback,
            }));
        }
        Ok([
            Route::official(
                &format!("https://raw.githubusercontent.com{REPO}{FEED}"),
                RouteKind::GitHubFeed,
            )?,
            Route::official(
                &format!("https://gitee.com{REPO}/raw{FEED}"),
                RouteKind::GiteeFeed,
            )?,
        ])
    }

    fn asset_routes(&self, candidate: &VerifiedCandidate) -> Result<Vec<Route>, AppUpdateError> {
        #[cfg(test)]
        if let Some(fixture) = &self.fixture {
            return Ok(fixture
                .assets
                .iter()
                .cloned()
                .map(|initial| Route {
                    initial,
                    kind: RouteKind::Loopback,
                })
                .collect());
        }
        let release = format!(
            "{REPO}/releases/download/{}/{}",
            candidate.version(),
            candidate.asset_name()
        );
        Ok(vec![
            Route::official(
                &format!("https://gitee.com{release}"),
                RouteKind::GiteeAsset,
            )?,
            Route::official(
                &format!("https://github.com{release}"),
                RouteKind::GitHubAsset,
            )?,
        ])
    }

    pub(super) async fn feeds(
        &self,
    ) -> Result<[Result<Vec<u8>, AppUpdateError>; 2], AppUpdateError> {
        let [primary, mirror] = self.feed_routes()?;
        let deadline = Instant::now() + self.feed_budget;
        let (primary, mirror) = tokio::join!(
            bounded(deadline, read_feed(primary)),
            bounded(deadline, read_feed(mirror)),
        );
        Ok([primary, mirror])
    }

    pub(super) async fn download(
        &self,
        candidate: &VerifiedCandidate,
        staging: &StagingArea,
        cancel: &AtomicBool,
    ) -> Result<PathBuf, AppUpdateError> {
        check_cancel(cancel)?;
        let destination = staging.directory.join(candidate.asset_name());
        let part = staging.directory.join("candidate.part");
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)
            .map_err(|source| AppUpdateError::io(&part, source))?;
        // The file is closed before cleanup (important on Windows). Drop also
        // handles cancellation by the caller dropping the asynchronous future.
        let mut partial = Partial {
            file: Some(file),
            path: part,
            promoted: false,
        };
        let deadline = Instant::now() + ASSET_BUDGET;
        let mut last_error = AppUpdateError::Route;
        for route in self.asset_routes(candidate)? {
            let result = tokio::select! {
                biased;
                () = wait_for_cancellation(cancel) => Err(AppUpdateError::Cancelled),
                result = bounded(deadline, read_asset(route, candidate, &mut partial, cancel, self.asset_idle_timeout())) => result,
            };
            match result {
                Ok(()) => {
                    partial.file.take();
                    check_cancel(cancel)?;
                    move_file_without_replace(&partial.path, &destination)
                        .map_err(|source| AppUpdateError::io(&destination, source))?;
                    partial.promoted = true;
                    return Ok(destination);
                }
                Err(
                    error @ (AppUpdateError::Cancelled
                    | AppUpdateError::Io { .. }
                    | AppUpdateError::TimedOut),
                ) => return Err(error),
                Err(error) => {
                    last_error = error;
                    partial.reset()?;
                }
            }
        }
        Err(last_error)
    }
}

struct Partial {
    file: Option<File>,
    path: PathBuf,
    promoted: bool,
}

impl Partial {
    fn reset(&mut self) -> Result<(), AppUpdateError> {
        let file = self.file.as_mut().ok_or(AppUpdateError::StagingClosed)?;
        file.set_len(0)
            .and_then(|()| file.rewind())
            .map_err(|source| AppUpdateError::io(&self.path, source))
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        self.file.take();
        if !self.promoted {
            let _ = fs::remove_file(&self.path);
        }
    }
}

async fn bounded<T>(
    deadline: Instant,
    request: impl Future<Output = Result<T, AppUpdateError>>,
) -> Result<T, AppUpdateError> {
    timeout_at(deadline, request)
        .await
        .map_err(|_| AppUpdateError::TimedOut)?
}

async fn request(
    route: Route,
    idle_timeout: Option<Duration>,
) -> Result<(Url, Response), AppUpdateError> {
    let initial = route.initial.clone();
    let mut builder = Client::builder()
        .https_only(initial.scheme() == "https")
        .referer(false)
        .no_proxy()
        .no_gzip()
        .user_agent("app-update-client")
        .redirect(redirect::Policy::none());
    if let Some(idle_timeout) = idle_timeout {
        builder = builder
            .connect_timeout(idle_timeout)
            .read_timeout(idle_timeout);
    }
    let client = builder
        .build()
        .map_err(|error| transport_error(&initial, error))?;
    let mut previous = Vec::new();
    let mut current = initial.clone();
    let response = loop {
        let response = client
            .get(current.clone())
            .header(header::ACCEPT_ENCODING, "identity")
            .send()
            .await
            .map_err(|error| transport_error(&initial, error.without_url()))?;
        match response.status() {
            StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT => {
                // Inspect Location before HTTP URI conversion, which drops fragments.
                let locations = response.headers().get_all(header::LOCATION);
                let mut locations = locations.iter();
                let next = locations
                    .next()
                    .and_then(|location| location.to_str().ok())
                    .and_then(|location| current.join(location).ok())
                    .filter(|_| locations.next().is_none())
                    .ok_or(AppUpdateError::Route)?;
                previous.push(current);
                if !route.permits(&previous, &next) {
                    return Err(AppUpdateError::Route);
                }
                current = next;
            }
            StatusCode::OK if route.complete(&previous) => break response,
            StatusCode::OK => return Err(AppUpdateError::Route),
            status => {
                return Err(AppUpdateError::Http {
                    status: status.as_u16(),
                });
            }
        }
    };
    if response.headers().contains_key(header::CONTENT_RANGE)
        || response
            .headers()
            .get_all(header::CONTENT_ENCODING)
            .iter()
            .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return Err(AppUpdateError::ResponseFormat);
    }
    Ok((initial, response))
}

async fn read_feed(route: Route) -> Result<Vec<u8>, AppUpdateError> {
    let (url, mut response) = request(route, None).await?;
    if response
        .content_length()
        .is_some_and(|size| size > MAX_FEED_BYTES as u64)
    {
        return Err(AppUpdateError::FeedTooLarge);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| transport_error(&url, error.without_url()))?
    {
        if chunk.len() > MAX_FEED_BYTES - bytes.len() {
            return Err(AppUpdateError::FeedTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn read_asset(
    route: Route,
    candidate: &VerifiedCandidate,
    partial: &mut Partial,
    cancel: &AtomicBool,
    idle_timeout: Duration,
) -> Result<(), AppUpdateError> {
    let (url, mut response) = request(route, Some(idle_timeout)).await?;
    let expected = candidate.size();
    if let Some(actual) = response.content_length()
        && actual != expected
    {
        return Err(AppUpdateError::Size { expected, actual });
    }
    let mut hash = Sha256::new();
    let mut actual = 0;
    let file = partial.file.as_mut().ok_or(AppUpdateError::StagingClosed)?;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| transport_error(&url, error.without_url()))?
    {
        check_cancel(cancel)?;
        actual += chunk.len() as u64;
        if actual > expected {
            return Err(AppUpdateError::Size { expected, actual });
        }
        file.write_all(&chunk)
            .map_err(|source| AppUpdateError::io(&partial.path, source))?;
        hash.update(chunk);
    }
    if actual != expected {
        return Err(AppUpdateError::Size { expected, actual });
    }
    if &<[u8; 32]>::from(hash.finalize()) != candidate.sha256() {
        return Err(AppUpdateError::Digest);
    }
    check_cancel(cancel)?;
    file.sync_all()
        .map_err(|source| AppUpdateError::io(&partial.path, source))
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), AppUpdateError> {
    if cancel.load(Ordering::Relaxed) {
        Err(AppUpdateError::Cancelled)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::{
        app_update::transport_tests::test_candidate,
        download::test_server::{TestServer, read_request, write_all},
    };
    use std::sync::{Mutex, mpsc};
    use tempfile::tempdir;

    const GITEE_RELEASE: &str = "https://gitee.com/MagicCube99/browser-harbor/releases/download/v0.9.13/BrowserHarbor-0.9.13-x64.exe";
    const GITEE_ATTACHMENT: &str = "https://gitee.com/MagicCube99/browser-harbor/attach_files/12345/download/BrowserHarbor-0.9.13-x64.exe";
    const GITEE_CDN: &str =
        "https://foruda.gitee.com/attach_file/123456789/browserharbor-0.9.13-x64.exe";
    const CDN_PARAMS: &str =
        "?token=synthetic%2Bvalue&ts=1234567890&attname=BrowserHarbor-0.9.13-x64.exe";

    #[test]
    fn gitee_asset_precedes_github_for_the_same_canonical_release() {
        let routes = Transport::official()
            .asset_routes(&test_candidate())
            .unwrap();
        let urls: Vec<_> = routes.iter().map(|route| route.initial.as_str()).collect();
        assert_eq!(
            urls,
            [
                GITEE_RELEASE,
                "https://github.com/MagicCube99/browser-harbor/releases/download/v0.9.13/BrowserHarbor-0.9.13-x64.exe"
            ]
        );
    }

    #[test]
    fn gitee_asset_requires_the_exact_ordered_redirect_chain() {
        let routes = Transport::official()
            .asset_routes(&test_candidate())
            .unwrap();
        let route = &routes[0];
        let initial: Url = GITEE_RELEASE.parse().unwrap();
        let attachment: Url = GITEE_ATTACHMENT.parse().unwrap();
        let cdn: Url = format!("{GITEE_CDN}{CDN_PARAMS}").parse().unwrap();
        let first = std::slice::from_ref(&initial);
        let both = [initial.clone(), attachment.clone()];
        let permits = |previous: &[Url], to: &Url| route.permits(previous, to);
        assert!(permits(first, &attachment));
        assert!(permits(&both, &cdn));
        assert!(!route.complete(&[]));
        assert!(!route.complete(first));
        assert!(route.complete(&both));
        let alternative_cdn: Url = format!(
            "{}?ts=123&attname=BrowserHarbor-0.9.13-x64.exe&token=synthetic%3D",
            GITEE_CDN.replace("123456789", "456")
        )
        .parse()
        .unwrap();
        assert!(permits(&both, &alternative_cdn));
        assert!(!permits(first, &cdn), "the CDN cannot be reached directly");
        assert!(!permits(&[], &attachment));
        assert!(!permits(&[attachment.clone(), initial.clone()], &cdn));
        assert!(!permits(&[initial.clone(), cdn.clone()], &cdn));
        assert!(!permits(&both, &attachment));
        assert!(!permits(
            &[initial.clone(), attachment.clone(), cdn],
            &attachment
        ));

        for bad_attachment in [
            GITEE_ATTACHMENT.replace("MagicCube99", "different-owner"),
            GITEE_ATTACHMENT.replace("MagicCube99", "magiccube99"),
            GITEE_ATTACHMENT.replace("browser-harbor", "another-repo"),
            GITEE_ATTACHMENT.replace("BrowserHarbor", "browserharbor"),
            GITEE_ATTACHMENT.replace("0.9.13", "0.9.12"),
            GITEE_ATTACHMENT.replace("gitee.com", "github.com"),
            GITEE_ATTACHMENT.replace("12345", "12345x"),
            GITEE_ATTACHMENT.replace("12345", ""),
            GITEE_ATTACHMENT.replace("12345", "999999999999999999999"),
            GITEE_ATTACHMENT.replace("/download/", "/extra/download/"),
            GITEE_ATTACHMENT.replace("/download/", "/%64ownload/"),
            format!("{GITEE_ATTACHMENT}?x=y"),
            format!("{GITEE_ATTACHMENT}#fragment"),
        ] {
            let bad_attachment: Url = bad_attachment.parse().unwrap();
            assert!(!permits(first, &bad_attachment));
            let cdn = format!("{GITEE_CDN}{CDN_PARAMS}").parse().unwrap();
            assert!(!permits(&[initial.clone(), bad_attachment], &cdn));
        }
        for bad_cdn in [
            GITEE_CDN.replace("foruda.gitee.com", "gitee.com"),
            GITEE_CDN.replace("foruda.gitee.com", "foruda.gitee.com.example.com"),
            GITEE_CDN.replace("foruda.gitee.com", "name:password@foruda.gitee.com"),
            GITEE_CDN.replace("foruda.gitee.com", "foruda.gitee.com:8443"),
            GITEE_CDN.replace("https://", "http://"),
            GITEE_CDN.replace("browserharbor", "BrowserHarbor"),
            GITEE_CDN.replace("0.9.13", "0.9.12"),
            GITEE_CDN.replace("123456789", "xyz"),
            GITEE_CDN.replace("123456789", "999999999999999999999"),
            GITEE_CDN.replace("/attach_file/", "/attach_file/extra/"),
        ] {
            assert!(!permits(
                &both,
                &format!("{bad_cdn}{CDN_PARAMS}").parse().unwrap()
            ));
        }
        for bad_query in [
            String::new(),
            CDN_PARAMS.replace("&ts=1234567890", ""),
            CDN_PARAMS.replace("1234567890", "12x"),
            CDN_PARAMS.replace("1234567890", ""),
            CDN_PARAMS.replace("1234567890", "999999999999999999999"),
            CDN_PARAMS.replace("synthetic%2Bvalue", ""),
            CDN_PARAMS.replace("synthetic%2Bvalue", &"a".repeat(4096)),
            CDN_PARAMS.replace("BrowserHarbor", "browserharbor"),
            CDN_PARAMS.replace("0.9.13", "0.9.12"),
            format!("{CDN_PARAMS}&token=duplicate"),
            format!("{CDN_PARAMS}&ts=1234"),
            format!("{CDN_PARAMS}&attname=BrowserHarbor-0.9.13-x64.exe"),
            format!("{CDN_PARAMS}&other=extra"),
            format!("{CDN_PARAMS}&"),
            format!("{CDN_PARAMS}#fragment"),
        ] {
            assert!(!permits(
                &both,
                &format!("{GITEE_CDN}{bad_query}").parse().unwrap()
            ));
        }
    }

    #[tokio::test]
    async fn idle_asset_body_leaves_time_for_fallback() {
        let (release, held) = mpsc::channel();
        let held = Mutex::new(held);
        let mirror = TestServer::start(move |mut socket| {
            read_request(&mut socket).unwrap();
            write_all(
                &mut socket,
                b"HTTP/1.1 200 OK\r\nContent-Length: 30\r\n\r\ns",
            )
            .unwrap();
            let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(5));
        })
        .unwrap();
        let primary = TestServer::start(|mut socket| {
            read_request(&mut socket).unwrap();
            write_all(
                &mut socket,
                b"HTTP/1.1 200 OK\r\nContent-Length: 30\r\n\r\nsynthetic application artifact",
            )
            .unwrap();
        })
        .unwrap();
        let url = |server: &TestServer| {
            format!("http://{}/asset", server.address())
                .parse()
                .unwrap()
        };
        let mut transport = Transport::fixture(
            [url(&mirror), url(&primary)],
            vec![url(&mirror), url(&primary)],
            Duration::from_secs(3),
        )
        .unwrap();
        transport.fixture.as_mut().unwrap().asset_idle_timeout = Duration::from_millis(400);
        let temp = tempdir().unwrap();
        let candidate = test_candidate();
        let staging = StagingArea::fixture(temp.path());
        let cancel = AtomicBool::new(false);
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            transport.download(&candidate, &staging, &cancel),
        )
        .await;
        let _ = release.send(());
        let staged = result.unwrap().unwrap();
        assert_eq!(fs::read(staged).unwrap(), b"synthetic application artifact");
    }

    #[test]
    fn production_redirects_stay_in_the_original_endpoint_class() {
        let [github, gitee] = Transport::official().feed_routes().unwrap();
        let mirror_alias: Url = format!("https://raw.giteeusercontent.com{REPO}/raw{FEED}")
            .parse()
            .unwrap();
        let gitee_start = std::slice::from_ref(&gitee.initial);
        assert!(gitee.permits(gitee_start, &mirror_alias));
        assert!(!gitee.permits(
            &[gitee.initial.clone(), mirror_alias.clone()],
            &gitee.initial
        ));
        assert!(!gitee.permits(gitee_start, &github.initial));
        assert!(!github.permits(std::slice::from_ref(&github.initial), &mirror_alias));
        for spelling in [
            format!("https://raw.giteeusercontent.com:8443{REPO}/raw{FEED}"),
            format!("https://named@raw.giteeusercontent.com{REPO}/raw{FEED}"),
            format!("http://raw.giteeusercontent.com{REPO}/raw{FEED}"),
            format!(
                "https://raw.giteeusercontent.com{REPO}/raw/metadata-live/assets/app-update.json"
            ),
        ] {
            assert!(!gitee.permits(gitee_start, &spelling.parse().unwrap()));
        }
    }

    #[test]
    fn github_asset_redirect_is_limited_to_release_cdn_and_canonical_filename() {
        let name = "BrowserHarbor-0.9.13-x64.exe";
        let asset = Route::official(
            &format!("https://github.com{REPO}/releases/download/v0.9.13/{name}"),
            RouteKind::GitHubAsset,
        )
        .unwrap();
        let path = "/github-production-release-asset/123/01234567-89ab-cdef-0123-456789abcdef";
        let query = format!("?response-content-disposition=attachment%3B%20filename%3D{name}");
        let cdn: Url = format!("https://release-assets.githubusercontent.com{path}{query}")
            .parse()
            .unwrap();
        let start = std::slice::from_ref(&asset.initial);
        assert!(asset.permits(start, &cdn));
        assert!(!asset.permits(&[asset.initial.clone(), cdn.clone()], &cdn));
        for spelling in [
            format!("https://objects.githubusercontent.com{path}{query}"),
            format!("https://release-assets.githubusercontent.com/unrelated{query}"),
            format!("https://release-assets.githubusercontent.com{path}{query}.zip"),
            format!(
                "https://release-assets.githubusercontent.com{path}{query}&response-content-disposition=duplicate"
            ),
        ] {
            assert!(!asset.permits(start, &spelling.parse().unwrap()));
        }
    }
}
