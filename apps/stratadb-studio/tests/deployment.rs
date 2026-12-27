//! The files in `deployments/` for running the studio as a service: the
//! configurations are valid, and the unit and the container are confined like
//! those of the server.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use stratadb_studio::config::{resolve, Overrides, StudioConfig};

const PASSWORD: &str = "a-long-enough-password";

fn file(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../deployments")
        .join(path)
}

fn text(path: &str) -> String {
    std::fs::read_to_string(file(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn config(path: &str, password: Option<&str>) -> Result<StudioConfig, String> {
    let o = Overrides {
        config: Some(file(path)),
        ..Overrides::default()
    };
    resolve(&o, password.map(str::to_owned), None)
}

#[test]
fn the_service_listens_on_loopback_and_asks_for_a_password() {
    let c = config("examples/studio.toml", Some(PASSWORD)).unwrap();
    assert_eq!(c.listen.to_string(), "127.0.0.1:7171");
    assert_eq!(c.data_dir, PathBuf::from("/var/lib/strata-studio"));
    // Without one in the environment it reads the file, which is not here.
    let e = config("examples/studio.toml", None).unwrap_err();
    assert!(e.contains("/etc/strata-studio/password"), "{e}");
}

#[test]
fn the_image_needs_a_password_and_has_tls() {
    let c = config("docker/studio.toml", Some(PASSWORD)).unwrap();
    assert!(c.tls.is_some() && !c.allow_insecure_http);
    assert_eq!(c.data_dir, PathBuf::from("/data"));
    let e = config("docker/studio.toml", None).unwrap_err();
    assert!(e.contains("requires studio authentication"), "{e}");
}

/// The directives below "# Hardening", without the paths a program writes to.
fn hardening(unit: &str) -> Vec<String> {
    let (_, rest) = unit.split_once("# Hardening\n").unwrap();
    rest.lines()
        .take_while(|l| !l.is_empty())
        .filter(|l| !l.starts_with("ReadWritePaths="))
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_unit_is_confined_like_that_of_the_server() {
    let studio = text("systemd/strata-studio.service");
    let server = hardening(&text("systemd/stratadb.service"));
    assert!(server.len() > 10, "{server:?}");
    assert_eq!(hardening(&studio), server);
    assert!(studio.contains("\nReadWritePaths=/var/lib/strata-studio\n"));
    assert!(studio.contains("\nUser=strata-studio\n"));
}

#[test]
fn the_container_is_confined_like_that_of_the_server() {
    let compose = text("compose/docker-compose.yml");
    let (server, studio) = compose.split_once("\n  strata-studio:\n").unwrap();
    for line in [
        "    read_only: true ",
        "    tmpfs:\n      - /tmp\n",
        "      - no-new-privileges:true\n",
        "    cap_drop: [ALL]\n",
    ] {
        assert!(server.contains(line) && studio.contains(line), "{line}");
    }
    // Published for this host only, and only started on request.
    assert!(studio.contains("- \"127.0.0.1:7171:7171\""));
    assert!(studio.contains("profiles: [studio]"));
    let user = "USER 10001:10001\n";
    assert!(text("docker/Dockerfile").contains(user));
    assert!(text("docker/Dockerfile.studio").contains(user));
}
