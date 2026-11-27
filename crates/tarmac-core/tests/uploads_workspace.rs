mod common;

use std::fs;
use std::time::Duration;

use tarmac_proto::{DirectoryFacts, Request, SystemSample, UPLOAD_PART_BYTES, UploadKind};

use common::{TestDaemon, create_fake_agent};

#[tokio::test]
async fn upload_handles_single_multipart_and_invalid_inputs() {
    let daemon = TestDaemon::start().await;
    let (client, _) = daemon.connect().await;
    let info = create_fake_agent(&client, &daemon.work_dir, None, None).await;

    let upload_id = "0123456789abcdef0123456789abcdef".to_owned();
    let part0 = vec![0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let part1 = b"tail-bytes".to_vec();

    let r0 = client
        .request(
            Request::Upload {
                session_id: info.session_id.clone(),
                instance_id: info.instance_id.clone(),
                upload_id: upload_id.clone(),
                kind: UploadKind::Png,
                part: 0,
                parts: 2,
                data: part0.clone(),
            },
            Duration::from_secs(5),
        )
        .await
        .expect("part 0 succeeds");
    assert!(r0.is_null());

    let r1 = client
        .request(
            Request::Upload {
                session_id: info.session_id.clone(),
                instance_id: info.instance_id.clone(),
                upload_id,
                kind: UploadKind::Png,
                part: 1,
                parts: 2,
                data: part1.clone(),
            },
            Duration::from_secs(5),
        )
        .await
        .expect("part 1 finishes upload");
    let saved_path = r1.as_str().expect("final part returns path");
    assert!(saved_path.ends_with(".png"));
    let disk_bytes = fs::read(saved_path).expect("saved upload exists");
    let mut expected = part0;
    expected.extend_from_slice(&part1);
    assert_eq!(disk_bytes, expected);

    // Path traversal / invalid uploadId fails cleanly.
    let bad_id = client
        .request(
            Request::Upload {
                session_id: info.session_id.clone(),
                instance_id: info.instance_id.clone(),
                upload_id: "../escape".to_owned(),
                kind: UploadKind::Jpg,
                part: 0,
                parts: 1,
                data: vec![1, 2, 3],
            },
            Duration::from_secs(5),
        )
        .await;
    assert!(bad_id.is_err());

    // Over-limit single part (> UPLOAD_PART_BYTES) fails cleanly.
    let too_large = client
        .request(
            Request::Upload {
                session_id: info.session_id.clone(),
                instance_id: info.instance_id.clone(),
                upload_id: "fedcba9876543210fedcba9876543210".to_owned(),
                kind: UploadKind::Png,
                part: 0,
                parts: 1,
                data: vec![0u8; UPLOAD_PART_BYTES + 1],
            },
            Duration::from_secs(5),
        )
        .await;
    assert!(too_large.is_err());

    daemon.stop().await;
}

#[tokio::test]
async fn workspace_and_system_requests_report_real_local_state() {
    let daemon = TestDaemon::start().await;
    let (client, _) = daemon.connect().await;

    let repo = daemon.work_dir.join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let absent = daemon.work_dir.join("missing");

    let facts: Vec<DirectoryFacts> = serde_json::from_value(
        client
            .request(
                Request::Workspace {
                    paths: vec![repo.display().to_string(), absent.display().to_string()],
                },
                Duration::from_secs(5),
            )
            .await
            .expect("workspace succeeds"),
    )
    .unwrap();
    assert_eq!(facts.len(), 2);
    assert!(facts[0].exists);
    assert_eq!(facts[0].branch, "main");
    assert!(!facts[1].exists);
    assert_eq!(facts[1].branch, "");

    assert!(
        client
            .request(
                Request::Workspace {
                    paths: vec!["relative/path".to_owned()],
                },
                Duration::from_secs(5),
            )
            .await
            .is_err()
    );

    let sample: SystemSample = serde_json::from_value(
        client
            .request(Request::System, Duration::from_secs(5))
            .await
            .expect("system sample succeeds"),
    )
    .unwrap();
    assert!(sample.cores >= 1);
    assert!(sample.mem_total > 0);
    assert!(sample.at > 0);

    daemon.stop().await;
}
