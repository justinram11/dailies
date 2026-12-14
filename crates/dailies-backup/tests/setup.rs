//! P9-T1 setup flow without a Google account: the folder connect, the first step of the
//! Drive config state machine (a dummy client ID; rclone only prints the question, no
//! network and no browser), and the client rules enforced before rclone is touched.

use dailies_backup::rclone::{self, Rclone, RcloneOptions};
use dailies_backup::remote::Remote;
use dailies_backup::setup::{self, ConnectDrive, OAuthClient, SetupError};
use dailies_core::Config;
use dailies_core::sidecar::{self, Sidecar};

fn rclone_exe() -> Option<std::path::PathBuf> {
    sidecar::locate(Sidecar::Rclone, &Config::default()).ok()
}

#[tokio::test]
async fn folder_connect_records_the_remote_in_the_app_config_dir() {
    let Some(exe) = rclone_exe() else {
        eprintln!("rclone not found; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let b = setup::connect_folder(
        &cfg_dir,
        exe.clone(),
        "dailies-folder",
        &dir.path().join("store"),
    )
    .await
    .unwrap();
    assert_eq!(b.rclone_remote, "dailies-folder:Dailies");
    assert_eq!(b.remote_type, "alias");
    let saved = Config::load_or_init(&cfg_dir).unwrap();
    assert_eq!(saved.backup, b);
    // rclone's own config lives under the app config dir, not in ~/.config/rclone.
    let conf = std::fs::read_to_string(rclone::config_path(&cfg_dir)).unwrap();
    assert!(
        conf.contains("[dailies-folder]") && conf.contains("type = alias"),
        "{conf}"
    );
    let rc = std::sync::Arc::new(setup::rclone_for(&cfg_dir, exe, ""));
    let remote = dailies_backup::RcloneRemote::new(rc.clone(), b.rclone_remote);
    remote.about().await.unwrap();
    rc.shutdown().await;
}

#[tokio::test]
async fn drive_config_state_machine_asks_for_a_browser_token() {
    let Some(exe) = rclone_exe() else {
        eprintln!("rclone not found; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let rc = Rclone::new(RcloneOptions {
        exe,
        config_path: dir.path().join("rclone.conf"),
        bwlimit: String::new(),
    });
    let q = rc
        .config_step(
            "probe",
            "drive",
            &[
                ("scope", "drive.file"),
                ("client_id", "000000000000-dummy.apps.googleusercontent.com"),
                ("client_secret", "dummy-secret"),
                ("config_is_local", "false"),
            ],
            None,
        )
        .await
        .unwrap()
        .expect("a question");
    assert_eq!(q.name, "config_token");
    let blob = q.authorize_blob().expect("authorize blob");
    // The blob carries the chosen client and scope to `rclone authorize`.
    let conf = std::fs::read_to_string(dir.path().join("rclone.conf")).unwrap();
    assert!(conf.contains("scope = drive.file"), "{conf}");
    assert!(conf.contains("client_id = 000000000000-dummy"), "{conf}");
    assert!(!conf.contains("token ="), "no token without a sign-in");
    assert!(blob.len() > 20);
    rc.config_delete("probe").await.unwrap();
}

#[tokio::test]
async fn bad_client_and_client_switch_are_refused_before_rclone_runs() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let missing_rclone = dir.path().join("no-rclone.exe");
    let own = |id: &str| {
        ConnectDrive::new(OAuthClient::Own {
            client_id: id.into(),
            client_secret: "s".into(),
        })
    };
    let r = setup::connect_drive(
        &cfg_dir,
        missing_rclone.clone(),
        &own("not-a-client"),
        false,
        &|_| {},
    )
    .await;
    assert!(matches!(r, Err(SetupError::InvalidClientId)), "{r:?}");
    let mut no_secret = own("1-a.apps.googleusercontent.com");
    no_secret.client = OAuthClient::Own {
        client_id: "1-a.apps.googleusercontent.com".into(),
        client_secret: " ".into(),
    };
    let r =
        setup::connect_drive(&cfg_dir, missing_rclone.clone(), &no_secret, false, &|_| {}).await;
    assert!(matches!(r, Err(SetupError::MissingSecret)), "{r:?}");
    // A backup exists with client A: connecting client B is refused.
    let mut cfg = Config::load_or_init(&cfg_dir).unwrap();
    cfg.backup.rclone_remote = "dailies-gdrive:Dailies".into();
    cfg.backup.remote_type = "drive".into();
    cfg.backup.client_id = "1-a.apps.googleusercontent.com".into();
    cfg.backup.scope = "drive.file".into();
    cfg.save(&cfg_dir).unwrap();
    let r = setup::connect_drive(
        &cfg_dir,
        missing_rclone,
        &own("2-b.apps.googleusercontent.com"),
        true,
        &|_| {},
    )
    .await;
    assert!(
        matches!(r, Err(SetupError::ClientSwitchRefused { .. })),
        "{r:?}"
    );
    assert_eq!(
        Config::load_or_init(&cfg_dir).unwrap().backup.client_id,
        "1-a.apps.googleusercontent.com",
        "config untouched"
    );
}
