//! A configured auth plane never falls back to the unconfigured mode.
//!
//! Bad or incomplete settings, an unsupported token profile, settings given
//! without the switch, and a provider that cannot be reached each stop
//! `pali serve` with a non-zero exit before it binds. These are subprocess
//! tests because the behaviour under test is process startup.
//!
//! Regressions that turn this red: a settings or discovery failure that is
//! logged and then served past, or the auth plane resolved after the
//! listener is bound.

#[path = "common/subprocess.rs"]
mod subprocess_support;

use std::time::Duration;

/// Settings for a configured plane whose provider is a closed local port.
fn configured(issuer: &str) -> Vec<(&'static str, String)> {
    vec![
        ("PALI_AUTH_PLANE", "janiform".into()),
        ("PALI_OIDC_ISSUER", issuer.into()),
        ("PALI_OIDC_CLIENT_ID", "pali-login".into()),
        (
            "PALI_OIDC_REDIRECT_URL",
            "https://pali.example/auth/callback".into(),
        ),
        ("PALI_ACCESS_TOKEN_PROFILE", "rfc9068".into()),
        (
            "PALI_ACCESS_TOKEN_AUDIENCE",
            "https://pali.example/mcp".into(),
        ),
    ]
}

fn closed_issuer() -> String {
    let port = portpicker::pick_unused_port().expect("no free port");
    format!("http://127.0.0.1:{port}")
}

/// Runs `pali serve` with `env` until it exits; returns whether it exited
/// successfully, and its stderr.
async fn serve(env: &[(&str, String)]) -> (bool, String) {
    let env: Vec<(&str, std::ffi::OsString)> = env.iter().map(|(n, v)| (*n, v.into())).collect();
    serve_os(&env).await
}

/// [`serve`], with values that need not be UTF-8.
async fn serve_os(env: &[(&str, std::ffi::OsString)]) -> (bool, String) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bind_port = portpicker::pick_unused_port().expect("no free port");
    let mut command = subprocess_support::pali_command();
    command
        .args([
            "serve",
            "--repo-path",
            tmp.path().to_str().expect("utf8 temp path"),
        ])
        .env("PALI_BIND", format!("127.0.0.1:{bind_port}"))
        .env("PALI_CONFIG", "");
    for (name, value) in env {
        command.env(name, value);
    }
    let output = tokio::time::timeout(Duration::from_secs(60), command.output())
        .await
        .expect("pali serve must exit, not serve")
        .expect("failed to run pali serve");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[tokio::test]
async fn an_unreachable_provider_stops_startup() {
    let (ok, stderr) = serve(&configured(&closed_issuer())).await;
    assert!(!ok, "must exit non-zero: {stderr}");
    assert!(stderr.contains("auth plane failed to start"), "{stderr}");
    assert!(!stderr.contains("listening on"), "{stderr}");
}

#[tokio::test]
async fn a_missing_setting_stops_startup() {
    let mut env = configured(&closed_issuer());
    env.retain(|(name, _)| *name != "PALI_ACCESS_TOKEN_AUDIENCE");
    let (ok, stderr) = serve(&env).await;
    assert!(!ok, "must exit non-zero: {stderr}");
    assert!(stderr.contains("PALI_ACCESS_TOKEN_AUDIENCE"), "{stderr}");
}

#[tokio::test]
async fn the_introspection_profile_stops_startup() {
    let mut env = configured(&closed_issuer());
    env.retain(|(name, _)| *name != "PALI_ACCESS_TOKEN_PROFILE");
    env.push(("PALI_ACCESS_TOKEN_PROFILE", "introspection".into()));
    let (ok, stderr) = serve(&env).await;
    assert!(!ok, "must exit non-zero: {stderr}");
    assert!(stderr.contains("not supported"), "{stderr}");
}

#[tokio::test]
async fn settings_without_the_switch_stop_startup() {
    let mut env = configured(&closed_issuer());
    env.retain(|(name, _)| *name != "PALI_AUTH_PLANE");
    let (ok, stderr) = serve(&env).await;
    assert!(!ok, "must exit non-zero: {stderr}");
    assert!(stderr.contains("PALI_AUTH_PLANE"), "{stderr}");
}

/// Unlike the string settings, an empty `PALI_AUTH_SESSION_TTL_SECS` does
/// not count as unset: it is not a number, so startup stops on it, with
/// the plane off as well as on (the configuration docs say so).
#[tokio::test]
async fn an_empty_session_ttl_stops_startup_in_both_modes() {
    let ttl = ("PALI_AUTH_SESSION_TTL_SECS", String::new());
    let mut on = configured(&closed_issuer());
    on.push(ttl.clone());
    for env in [vec![ttl.clone()], on] {
        let (ok, stderr) = serve(&env).await;
        assert!(!ok, "must exit non-zero: {stderr}");
        assert!(stderr.contains("--auth-session-ttl-secs"), "{stderr}");
        assert!(stderr.contains("invalid value"), "{stderr}");
        assert!(!stderr.contains("auth plane: none"), "{stderr}");
    }
}

#[tokio::test]
async fn an_unknown_plane_stops_startup() {
    let (ok, stderr) = serve(&[("PALI_AUTH_PLANE", "jainform".into())]).await;
    assert!(!ok, "must exit non-zero: {stderr}");
    assert!(stderr.contains("unknown auth plane"), "{stderr}");
}

/// Not valid UTF-8; the bytes stand in for a secret and must never be
/// printed.
#[cfg(unix)]
fn not_utf8() -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt as _;
    std::ffi::OsString::from_vec(b"sec\xffret-bytes".to_vec())
}

/// A client secret that is set but not UTF-8 is not treated as unset: with
/// the plane off it is a setting given without the switch, and with the
/// plane on it is not silently dropped. Startup refuses either way, without
/// printing the value.
#[cfg(unix)]
#[tokio::test]
async fn a_non_utf8_client_secret_stops_startup_in_both_modes() {
    let off = [("PALI_OIDC_CLIENT_SECRET", not_utf8())];
    let mut on: Vec<(&str, std::ffi::OsString)> = configured(&closed_issuer())
        .into_iter()
        .map(|(n, v)| (n, v.into()))
        .collect();
    on.push(("PALI_OIDC_CLIENT_SECRET", not_utf8()));
    for env in [&off[..], &on[..]] {
        let (ok, stderr) = serve_os(env).await;
        assert!(!ok, "must exit non-zero: {stderr}");
        assert!(stderr.contains("PALI_OIDC_CLIENT_SECRET"), "{stderr}");
        assert!(stderr.contains("not valid UTF-8"), "{stderr}");
        assert!(!stderr.contains("ret-bytes"), "value printed: {stderr}");
        assert!(!stderr.contains("auth plane: none"), "{stderr}");
    }
}

/// The settings clap reads behave the same: a non-UTF-8 value stops
/// startup rather than counting as unset.
#[cfg(unix)]
#[tokio::test]
async fn a_non_utf8_setting_read_by_the_cli_stops_startup() {
    for name in [
        "PALI_AUTH_PLANE",
        "PALI_OIDC_ISSUER",
        "PALI_ACCESS_TOKEN_AUDIENCE",
    ] {
        let (ok, stderr) = serve_os(&[(name, not_utf8())]).await;
        assert!(!ok, "{name}: must exit non-zero: {stderr}");
        assert!(!stderr.contains("auth plane: none"), "{name}: {stderr}");
        assert!(
            !stderr.contains("ret-bytes"),
            "{name}: value printed: {stderr}"
        );
    }
}
