use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::Arc,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use serde_json::json;
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixListener,
};

use super::{
    AdapterStatus, BoxFuture, ContainerAction, ContainerActionError, ContainerActionResult,
    ContainerDetailError, ContainerHealthStatus, ContainerIssueCode, ContainerIssueSource,
    ContainerMountKind, ContainerState, Containers, DockerSource, PortBindScope, PortProtocol,
    PrepareActionOutcome,
    sanitize::{
        build_env_preview, sanitize_command_string, sanitize_command_tokens, validate_container_id,
    },
    unix_http::{
        ProbeError, SocketScope, VerifiedSocket, get_json_bytes, post_empty,
        resolve_docker_socket_with,
    },
};
use crate::repositories::settings::SettingsRepository;

struct TempSocketSource {
    socket_path: PathBuf,
    scope: SocketScope,
    uid: u32,
}

impl DockerSource for TempSocketSource {
    fn resolve_socket(&self) -> Result<VerifiedSocket, ProbeError> {
        let runtime = (self.scope == SocketScope::Rootless)
            .then(|| self.socket_path.parent().unwrap())
            .map(Path::to_path_buf);
        let system = if self.scope == SocketScope::System {
            self.socket_path.clone()
        } else {
            self.socket_path
                .parent()
                .unwrap()
                .join("missing-system.sock")
        };
        resolve_docker_socket_with(&system, runtime.as_deref(), self.uid)
    }

    fn get_json<'a>(
        &'a self,
        socket: &'a VerifiedSocket,
        request_path: &'a str,
        max_body_bytes: usize,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<Vec<u8>, ProbeError>> {
        Box::pin(get_json_bytes(
            socket,
            request_path,
            max_body_bytes,
            deadline,
        ))
    }

    fn post_action<'a>(
        &'a self,
        socket: &'a VerifiedSocket,
        request_path: &'a str,
        max_body_bytes: usize,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<(u16, Vec<u8>), ProbeError>> {
        Box::pin(post_empty(socket, request_path, max_body_bytes, deadline))
    }
}

fn http_ok_json(body: &str, chunked: bool) -> Vec<u8> {
    if chunked {
        let mid = body.len() / 2;
        let part1 = &body[..mid];
        let part2 = &body[mid..];
        let mut out =
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n"
                .to_string()
                .into_bytes();
        if !part1.is_empty() {
            out.extend_from_slice(format!("{:x}\r\n{part1}\r\n", part1.len()).as_bytes());
        }
        if !part2.is_empty() {
            out.extend_from_slice(format!("{:x}\r\n{part2}\r\n", part2.len()).as_bytes());
        }
        out.extend_from_slice(b"0\r\n\r\n");
        out
    } else {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }
}

async fn read_request_line(stream: &mut tokio::net::UnixStream) -> String {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 4096 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    text.lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_owned()
}

#[test]
fn socket_resolution_rejects_symlinks_regular_files_and_handles_missing_and_rootless() {
    let dir = tempdir().unwrap();
    let uid = rustix::process::geteuid().as_raw();
    let system_sock = dir.path().join("system.sock");
    let runtime_dir = dir.path().join("runtime");
    fs::create_dir(&runtime_dir).unwrap();
    fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();

    // Missing both -> SocketMissing
    assert_eq!(
        resolve_docker_socket_with(&system_sock, Some(&runtime_dir), uid),
        Err(ProbeError::SocketMissing)
    );

    // Symlink system socket -> UnsupportedSocket (e.g. podman-docker)
    let target = dir.path().join("target.sock");
    fs::write(&target, b"").unwrap();
    symlink(&target, &system_sock).unwrap();
    assert!(matches!(
        resolve_docker_socket_with(&system_sock, Some(&runtime_dir), uid),
        Err(ProbeError::UnsupportedSocket(_))
    ));
    fs::remove_file(&system_sock).unwrap();

    // Regular file instead of socket -> UnsupportedSocket
    fs::write(&system_sock, b"not a socket").unwrap();
    assert!(matches!(
        resolve_docker_socket_with(&system_sock, Some(&runtime_dir), uid),
        Err(ProbeError::UnsupportedSocket(_))
    ));
    fs::remove_file(&system_sock).unwrap();

    // Permission-denied parent on system socket does not silently fall back to rootless
    let locked_parent = dir.path().join("locked");
    fs::create_dir(&locked_parent).unwrap();
    let locked_sys = locked_parent.join("docker.sock");
    fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o000)).unwrap();
    let denied_result = resolve_docker_socket_with(&locked_sys, Some(&runtime_dir), uid);
    fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o700)).unwrap();
    if uid != 0 {
        assert_eq!(denied_result, Err(ProbeError::PermissionDenied));
    }

    // Real rootless UnixListener socket inside 0700 runtime_dir
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let rootless_sock = runtime_dir.join("docker.sock");
        let _listener = UnixListener::bind(&rootless_sock).unwrap();
        let verified = resolve_docker_socket_with(&system_sock, Some(&runtime_dir), uid).unwrap();
        assert_eq!(verified.scope, SocketScope::Rootless);
        assert_eq!(verified.path, rootless_sock);
    });
}

#[test]
fn mock_docker_daemon_handles_version_chunked_compose_and_secret_stripping() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let dir = tempdir().unwrap();
        let app_data = dir.path().join("app-data");
        let proj_dir = dir.path().join("my-app");
        fs::create_dir_all(&proj_dir).unwrap();

        let repo = SettingsRepository::open(&app_data).await.unwrap();
        let (_, project) = repo.projects().register(proj_dir.clone()).await.unwrap();
        let projects = repo.projects().list().await.unwrap();

        let sock_path = dir.path().join("docker.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let uid = rustix::process::geteuid().as_raw();

        let container_id = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
        let proj_str = proj_dir.to_str().unwrap().to_owned();
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let req_path = read_request_line(&mut stream).await;
                let resp = match req_path.as_str() {
                    "/version" => http_ok_json(
                        &json!({
                            "Version": "28.1.0",
                            "ApiVersion": "1.49",
                            "MinAPIVersion": "1.44",
                            "Platform": { "Name": "Docker Engine - Community" }
                        })
                        .to_string(),
                        false,
                    ),
                    "/v1.47/containers/json?all=1" => http_ok_json(
                        &json!([
                            {
                                "Id": container_id,
                                "Names": ["/api\u{202e}server"],
                                "Image": "node:22-alpine",
                                "Command": "node server.js --token super_secret_tok --api-key=secret_val",
                                "Created": 1764100000,
                                "Ports": [
                                    { "IP": "127.0.0.1", "PrivatePort": 3000, "PublicPort": 3000, "Type": "tcp" },
                                    { "PrivatePort": 9229, "Type": "tcp" }
                                ],
                                "Labels": {
                                    "com.docker.compose.project": "web-stack",
                                    "com.docker.compose.service": "api",
                                    "com.docker.compose.container-number": "1",
                                    "com.docker.compose.oneoff": "False",
                                    "com.docker.compose.project.working_dir": proj_str
                                },
                                "State": "running",
                                "Status": "Up 2 hours (healthy)"
                            }
                        ])
                        .to_string(),
                        true,
                    ),
                    "/v1.47/images/json" => http_ok_json(
                        &json!([
                            {
                                "Id": "sha256:1111222233334444555566667777888899990000aaaabbbbccccddddeeeeffff",
                                "RepoTags": ["ghcr.io/example/node:22-alpine"],
                                "Size": 123_456_789,
                                "Containers": 1,
                                "Created": 1764000000
                            }
                        ])
                        .to_string(),
                        false,
                    ),
                    "/v1.47/networks" => http_ok_json(
                        &json!([
                            {
                                "Id": "9999888877776666",
                                "Name": "web-stack_default",
                                "Driver": "bridge",
                                "Scope": "local",
                                "Internal": false,
                                "Attachable": true,
                                "Labels": { "com.docker.compose.project": "web-stack" }
                            }
                        ])
                        .to_string(),
                        false,
                    ),
                    "/v1.47/volumes" => http_ok_json(
                        &json!({
                            "Volumes": [
                                {
                                    "Name": "web-stack_pgdata",
                                    "Driver": "local",
                                    "Scope": "local",
                                    "CreatedAt": "2026-11-25T10:00:00Z",
                                    "Labels": { "com.docker.compose.project": "web-stack" }
                                }
                            ]
                        })
                        .to_string(),
                        false,
                    ),
                    path if path == format!("/v1.47/containers/{container_id}/json") => {
                        http_ok_json(
                            &json!({
                                "Id": container_id,
                                "Name": "/api\u{202e}server",
                                "Created": "2026-11-25T12:00:00Z",
                                "Image": "sha256:1111222233334444",
                                "State": {
                                    "Status": "running",
                                    "ExitCode": 0,
                                    "Error": "",
                                    "StartedAt": "2026-11-25T12:00:01Z",
                                    "FinishedAt": "0001-01-01T00:00:00Z",
                                    "Health": { "Status": "healthy" }
                                },
                                "HostConfig": {
                                    "NetworkMode": "web-stack_default",
                                    "RestartPolicy": { "Name": "unless-stopped", "MaximumRetryCount": 3 }
                                },
                                "Mounts": [
                                    {
                                        "Type": "bind",
                                        "Source": "/home/secret/host/path",
                                        "Destination": "/app",
                                        "RW": false
                                    },
                                    {
                                        "Type": "volume",
                                        "Name": "web-stack_pgdata",
                                        "Destination": "/var/lib/postgresql/data",
                                        "RW": true
                                    }
                                ],
                                "Config": {
                                    "Image": "node:22-alpine",
                                    "WorkingDir": "/app",
                                    "Entrypoint": ["docker-entrypoint.sh"],
                                    "Cmd": ["node", "server.js", "--password", "raw-secret-pw", "-e", "DATABASE_URL=postgres://user:pass@localhost/db"],
                                    "Env": [
                                        "NODE_ENV=production",
                                        "PORT=3000",
                                        "DATABASE_URL=postgres://secret:password@db:5432/app",
                                        "OPENAI_API_KEY=sk-secret-value-123456"
                                    ],
                                    "Labels": {
                                        "com.docker.compose.project": "web-stack",
                                        "com.docker.compose.service": "api",
                                        "com.docker.compose.container-number": "1",
                                        "com.docker.compose.oneoff": "false",
                                        "com.docker.compose.project.working_dir": proj_str
                                    }
                                },
                                "NetworkSettings": {
                                    "Ports": {
                                        "3000/tcp": [{ "HostIp": "127.0.0.1", "HostPort": "3000" }],
                                        "9229/tcp": null
                                    },
                                    "Networks": {
                                        "web-stack_default": {
                                            "IPAddress": "172.18.0.2",
                                            "GlobalIPv6Address": ""
                                        }
                                    }
                                }
                            })
                            .to_string(),
                            false,
                        )
                    }
                    _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
                };
                let _ = stream.write_all(&resp).await;
                let _ = stream.shutdown().await;
            }
        });

        let containers = Containers::with_source(Arc::new(TempSocketSource {
            socket_path: sock_path.clone(),
            scope: SocketScope::System,
            uid,
        }));

        let snap = containers.inventory(&projects).await;
        assert_eq!(snap.adapter_status, AdapterStatus::Available);
        assert_eq!(snap.socket_scope, Some(SocketScope::System));
        assert_eq!(snap.engine_version.as_deref(), Some("28.1.0"));
        assert_eq!(snap.api_version.as_deref(), Some("1.47"));
        assert!(snap.issues.is_empty(), "{:?}", snap.issues);
        assert_eq!(snap.containers.len(), 1);
        let c = &snap.containers[0];
        assert_eq!(c.name, "api\\u{202e}server");
        assert!(!c.command_preview.contains("super_secret_tok"));
        assert!(!c.command_preview.contains("secret_val"));
        assert_eq!(c.state, ContainerState::Running);
        assert_eq!(c.health, ContainerHealthStatus::Healthy);
        assert_eq!(c.ports.len(), 2);
        assert_eq!(c.ports[0].scope, PortBindScope::Loopback);
        assert_eq!(c.ports[0].protocol, PortProtocol::Tcp);
        assert_eq!(c.ports[1].scope, PortBindScope::Internal);
        let compose = c.compose.as_ref().unwrap();
        assert_eq!(compose.project, "web-stack");
        assert_eq!(compose.service.as_deref(), Some("api"));
        assert_eq!(compose.container_number, Some(1));
        assert!(!compose.one_off);
        assert_eq!(compose.project_id.as_deref(), Some(project.id()));

        assert_eq!(snap.images.len(), 1);
        assert_eq!(snap.images[0].repository, "ghcr.io/example/node");
        assert_eq!(snap.images[0].tag, "22-alpine");
        assert_eq!(snap.networks.len(), 1);
        assert_eq!(snap.volumes.len(), 1);

        let detail = containers
            .inspect_container(container_id, &projects)
            .await
            .unwrap();
        let serialized = serde_json::to_string(&detail).unwrap();
        assert!(!serialized.contains("raw-secret-pw"));
        assert!(!serialized.contains("sk-secret-value"));
        assert!(!serialized.contains("postgres://secret"));
        assert!(!serialized.contains("/home/secret/host/path"));
        assert_eq!(
            detail.env_preview.visible_names,
            vec!["NODE_ENV".to_owned(), "PORT".to_owned()]
        );
        assert_eq!(detail.env_preview.redacted_count, 2);
        assert_eq!(detail.finished_at, None);
        assert_eq!(detail.mounts[0].kind, ContainerMountKind::Bind);
        assert!(detail.mounts[0].read_only);
        assert_eq!(detail.mounts[1].kind, ContainerMountKind::Volume);
        assert_eq!(
            detail.mounts[1].volume_name.as_deref(),
            Some("web-stack_pgdata")
        );

        let bad_id = containers.inspect_container("../version", &projects).await;
        assert_eq!(bad_id, Err(ContainerDetailError::InvalidId));

        let missing = containers
            .inspect_container("00000000000000000000000000000000", &projects)
            .await;
        assert_eq!(missing, Err(ContainerDetailError::NotFound));

        server_task.abort();
        repo.pool().close().await;
    });
}

#[test]
fn podman_and_old_docker_api_versions_report_unsupported_api() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        for version_json in [
            json!({
                "Version": "5.3.0",
                "ApiVersion": "1.41",
                "Platform": { "Name": "Podman Engine" },
                "Components": [{ "Name": "Podman Engine", "Version": "5.3.0" }]
            }),
            json!({
                "Version": "19.03.15",
                "ApiVersion": "1.40",
                "Platform": { "Name": "Docker Engine" }
            }),
            json!({
                "Version": "99.0",
                "ApiVersion": "1.52",
                "MinAPIVersion": "2.0"
            }),
        ] {
            let dir = tempdir().unwrap();
            let sock_path = dir.path().join("docker.sock");
            let listener = UnixListener::bind(&sock_path).unwrap();
            let uid = rustix::process::geteuid().as_raw();
            let body = version_json.to_string();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = read_request_line(&mut stream).await;
                let _ = stream.write_all(&http_ok_json(&body, false)).await;
                let _ = stream.shutdown().await;
            });
            let containers = Containers::with_source(Arc::new(TempSocketSource {
                socket_path: sock_path,
                scope: SocketScope::System,
                uid,
            }));
            let snap = containers.inventory(&[]).await;
            assert_eq!(snap.adapter_status, AdapterStatus::UnsupportedApi);
            assert_eq!(snap.issues[0].source, ContainerIssueSource::Engine);
            server.abort();
        }
    });
}

#[test]
fn oversized_response_and_hung_daemon_fail_safely_within_budget() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let dir = tempdir().unwrap();
        let sock_path = dir.path().join("docker.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let count = hits_clone.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let _ = read_request_line(&mut stream).await;
                    if count == 0 {
                        // Oversized Content-Length (> 512 KiB)
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{{}}",
                            1024 * 1024
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                    } else {
                        // Hung daemon: sleep past 1.5s deadline
                        tokio::time::sleep(Duration::from_secs(3)).await;
                    }
                });
            }
        });

        let containers = Containers::with_source(Arc::new(TempSocketSource {
            socket_path: sock_path,
            scope: SocketScope::System,
            uid,
        }));

        let oversized = containers.inventory(&[]).await;
        assert_eq!(oversized.adapter_status, AdapterStatus::DaemonUnavailable);
        assert_eq!(oversized.issues[0].code, ContainerIssueCode::MalformedData);

        let started = Instant::now();
        let timed_out = containers.inventory(&[]).await;
        assert!(started.elapsed() < Duration::from_millis(2_500));
        assert_eq!(timed_out.adapter_status, AdapterStatus::DaemonUnavailable);
        assert_eq!(timed_out.issues[0].code, ContainerIssueCode::Timeout);

        server.abort();
    });
}

#[test]
fn unavailable_projects_and_sanitizers_protect_paths_and_secrets() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let dir = tempdir().unwrap();
        let app_data = dir.path().join("app-data");
        let proj = dir.path().join("removed-proj");
        fs::create_dir(&proj).unwrap();
        let repo = SettingsRepository::open(&app_data).await.unwrap();
        repo.projects().register(proj.clone()).await.unwrap();
        fs::remove_dir_all(&proj).unwrap();
        let projects = repo.projects().list().await.unwrap();

        let mut labels = BTreeMap::new();
        labels.insert("com.docker.compose.project".into(), "stack".into());
        labels.insert(
            "com.docker.compose.project.working_dir".into(),
            proj.to_str().unwrap().into(),
        );
        let compose = super::sanitize::extract_compose_metadata(&labels, &projects).unwrap();
        assert_eq!(compose.project_id, None);
        repo.pool().close().await;
    });

    assert_eq!(
        validate_container_id("abc123456789"),
        Some("abc123456789".into())
    );
    assert_eq!(validate_container_id("../version"), None);
    assert_eq!(validate_container_id("short"), None);

    let tokens = sanitize_command_tokens(&[
        "app".into(),
        "--password".into(),
        "hunter2".into(),
        "--token=abc".into(),
        "-e".into(),
        "GITHUB_TOKEN=ghp_123".into(),
    ]);
    assert_eq!(
        tokens,
        vec![
            "app",
            "--password",
            "[REDACTED]",
            "--token=[REDACTED]",
            "-e",
            "GITHUB_TOKEN=[REDACTED]",
        ]
    );
    assert!(!sanitize_command_string("cmd --secret mypass").contains("mypass"));

    let env = build_env_preview(&[
        "PORT=8080".into(),
        "AWS_SECRET_ACCESS_KEY=xyz".into(),
        "DATABASE_URL=postgres://u:p@h/d".into(),
    ]);
    assert_eq!(env.visible_names, vec!["PORT"]);
    assert_eq!(env.redacted_count, 2);
}

#[test]
fn lifecycle_actions_handle_204_304_identity_change_sanitized_errors_and_nonblocking_inventory() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let dir = tempdir().unwrap();
        let sock_path = dir.path().join("docker.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let uid = rustix::process::geteuid().as_raw();

        let id = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
        let state_mode = Arc::new(AtomicUsize::new(0));
        // 0 = exited, 1 = running, 2 = replaced image/created, 3 = conflict 409 with path/secret, 4 = 304 not modified
        let state_clone = state_mode.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mode = state_clone.clone();
                tokio::spawn(async move {
                    let req_path = read_request_line(&mut stream).await;
                    let cur = mode.load(Ordering::SeqCst);
                    if req_path == "/version" {
                        let _ = stream
                            .write_all(&http_ok_json(
                                &json!({
                                    "Version": "28.1.0",
                                    "ApiVersion": "1.47",
                                    "Platform": { "Name": "Docker Engine" }
                                })
                                .to_string(),
                                false,
                            ))
                            .await;
                    } else if matches!(
                        req_path.as_str(),
                        "/v1.47/containers/json?all=1" | "/v1.47/images/json" | "/v1.47/networks"
                    ) {
                        let _ = stream.write_all(&http_ok_json("[]", false)).await;
                    } else if req_path == "/v1.47/volumes" {
                        let _ = stream.write_all(&http_ok_json(r#"{"Volumes":[]}"#, false)).await;
                    } else if req_path == format!("/v1.47/containers/{id}/json") {
                        let (status, image_id, created) = match cur {
                            0 => ("exited", "sha256:aaa", "2026-11-25T10:00:00Z"),
                            1 | 3 | 4 => ("running", "sha256:aaa", "2026-11-25T10:00:00Z"),
                            2 => ("exited", "sha256:bbb", "2026-11-26T00:00:00Z"),
                            _ => ("dead", "sha256:aaa", "2026-11-25T10:00:00Z"),
                        };
                        let body = json!({
                            "Id": id,
                            "Name": "/api-svc",
                            "Created": created,
                            "Image": image_id,
                            "State": { "Status": status, "ExitCode": 0 },
                            "Config": { "Image": "node:22", "Cmd": ["node"] }
                        })
                        .to_string();
                        let _ = stream.write_all(&http_ok_json(&body, false)).await;
                    } else if req_path == format!("/v1.47/containers/{id}/start") {
                        mode.store(1, Ordering::SeqCst);
                        let _ = stream
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .await;
                    } else if req_path == format!("/v1.47/containers/{id}/stop?t=10") {
                        if cur == 3 {
                            let err = json!({
                                "message": "cannot stop /home/secret/path Bearer tok_123"
                            })
                            .to_string();
                            let resp = format!(
                                "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{err}",
                                err.len()
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                        } else if cur == 4 {
                            let _ = stream
                                .write_all(b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n")
                                .await;
                        } else {
                            // Sleep briefly so test can verify inventory stays non-blocking during stop
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            mode.store(0, Ordering::SeqCst);
                            let _ = stream
                                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                    } else if req_path == format!("/v1.47/containers/{id}/restart?t=10") {
                        mode.store(1, Ordering::SeqCst);
                        let _ = stream
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .await;
                    } else {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                            .await;
                    }
                    let _ = stream.shutdown().await;
                });
            }
        });

        let containers = Arc::new(Containers::with_source(Arc::new(TempSocketSource {
            socket_path: sock_path,
            scope: SocketScope::System,
            uid,
        })));

        // Start from exited -> 204 Completed -> running
        let prepared = match containers
            .prepare_action(id, ContainerAction::Start, &[])
            .await
            .unwrap()
        {
            PrepareActionOutcome::NeedsConfirmation(p) => p,
            other => panic!("expected confirmation, got {other:?}"),
        };
        let started = containers.commit_action(&prepared, &[]).await.unwrap();
        assert!(matches!(
            started,
            ContainerActionResult::Completed { ref detail } if detail.state == ContainerState::Running
        ));

        // Already running -> AlreadyInState without dialog
        let already = containers
            .prepare_action(id, ContainerAction::Start, &[])
            .await
            .unwrap();
        assert!(matches!(already, PrepareActionOutcome::AlreadyInState(_)));

        // Stop while sleeping 250ms does NOT block concurrent inventory()
        let stop_prep = match containers
            .prepare_action(id, ContainerAction::Stop, &[])
            .await
            .unwrap()
        {
            PrepareActionOutcome::NeedsConfirmation(p) => p,
            other => panic!("expected confirmation, got {other:?}"),
        };
        let c_stop = containers.clone();
        let stop_handle = tokio::spawn(async move { c_stop.commit_action(&stop_prep, &[]).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        let t0 = Instant::now();
        let inv = containers.inventory(&[]).await;
        assert_eq!(inv.adapter_status, AdapterStatus::Available);
        assert!(t0.elapsed() < Duration::from_millis(150));
        let stopped = stop_handle.await.unwrap().unwrap();
        assert!(matches!(
            stopped,
            ContainerActionResult::Completed { ref detail } if detail.state == ContainerState::Exited
        ));

        // Container identity changed between prepare and commit -> IdentityChanged
        let prep_before_replace = match containers
            .prepare_action(id, ContainerAction::Start, &[])
            .await
            .unwrap()
        {
            PrepareActionOutcome::NeedsConfirmation(p) => p,
            other => panic!("expected confirmation, got {other:?}"),
        };
        state_mode.store(2, Ordering::SeqCst);
        assert_eq!(
            containers
                .commit_action(&prep_before_replace, &[])
                .await
                .unwrap_err(),
            ContainerActionError::IdentityChanged
        );

        // 304 Not Modified -> AlreadyInState
        state_mode.store(1, Ordering::SeqCst);
        let stop_304 = match containers
            .prepare_action(id, ContainerAction::Stop, &[])
            .await
            .unwrap()
        {
            PrepareActionOutcome::NeedsConfirmation(p) => p,
            other => panic!("expected confirmation, got {other:?}"),
        };
        state_mode.store(4, Ordering::SeqCst);
        let res_304 = containers.commit_action(&stop_304, &[]).await.unwrap();
        assert!(matches!(res_304, ContainerActionResult::AlreadyInState { .. }));

        // 409 error sanitizes paths/secrets cleanly
        state_mode.store(1, Ordering::SeqCst);
        let stop_err_prep = match containers
            .prepare_action(id, ContainerAction::Stop, &[])
            .await
            .unwrap()
        {
            PrepareActionOutcome::NeedsConfirmation(p) => p,
            other => panic!("expected confirmation, got {other:?}"),
        };
        state_mode.store(3, Ordering::SeqCst);
        let err = containers
            .commit_action(&stop_err_prep, &[])
            .await
            .unwrap_err();
        match err {
            ContainerActionError::Failed(msg) => {
                assert!(!msg.contains("/home/secret/path"), "{msg}");
                assert!(!msg.contains("tok_123"), "{msg}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        server.abort();
    });
}
