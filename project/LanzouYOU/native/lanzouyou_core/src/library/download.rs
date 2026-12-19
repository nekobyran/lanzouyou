use std::{
    fs::{self},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use crate::{
    error::{CoreError, CoreResult},
    operation::OperationHandle,
    validation,
};

use super::{
    direct_link::{self, DirectLinkLease, ResolvedDirectLink},
    filename,
    model::LibraryDownloadResult,
    resolve,
    session::wait_cooperatively,
    transfer::{
        process_transfers, EntityValidator, RangeRequest, RangeResponseAction, RangeTransferResult,
        TransferControl, TransferMetadata, TransferPaths, TransferState, WorkerDirective,
        WorkerLease,
    },
    url::{normalize_public_share_url, SecurityPolicy},
};

pub(crate) fn download(
    source_id: &str,
    share_url: &str,
    password: &str,
    destination_directory: &str,
    policy: SecurityPolicy,
    exchange_delays: resolve::DirectExchangeDelays,
    operation: Option<&OperationHandle>,
) -> CoreResult<LibraryDownloadResult> {
    if let Some(operation) = operation {
        operation.check_cancelled()?;
        operation.set_total_units(1);
    }
    let directory = validate_destination_directory(destination_directory)?;
    let canonical_share_url = normalize_public_share_url(share_url, &policy)?;
    let mut transfer = begin_transfer(operation)?;

    let mut lease = match resolve_cached(
        source_id,
        &canonical_share_url,
        password,
        &policy,
        exchange_delays,
        operation,
    ) {
        Ok(lease) => lease,
        Err(error) => {
            finish_transfer_error(&transfer, &error, 0);
            return Err(error);
        }
    };
    validation::safe_filename(lease.file_name())?;
    let file_name = lease.file_name().to_owned();
    let final_path = directory.join(&file_name);
    if final_path.exists() {
        let error = already_exists();
        finish_transfer_error(&transfer, &error, 0);
        return Err(error);
    }
    let paths = TransferPaths::for_target(&directory, &file_name)?;
    let mut part_file = paths.open_part()?;
    let mut metadata = paths.load_or_new(source_id, &canonical_share_url, &file_name, 0, 0)?;
    if paths.repair_part(&mut part_file, &mut metadata)? || !paths.metadata.exists() {
        paths.write_metadata_atomic(&metadata, source_id, &canonical_share_url)?;
    }
    if metadata.committed_bytes > 0 && metadata.validator().if_range_value().is_none() {
        part_file.set_len(0)?;
        part_file.sync_all()?;
        metadata.committed_bytes = 0;
        paths.write_metadata_atomic(&metadata, source_id, &canonical_share_url)?;
    }

    if let Some((control, worker)) = transfer.as_mut() {
        match activate_transfer(control, *worker, operation, metadata.committed_bytes) {
            Ok(next) => *worker = next,
            Err(error) => {
                finish_transfer_error(&transfer, &error, metadata.committed_bytes);
                if error.code == "cancelled" {
                    drop(part_file);
                    cleanup_unless_preserved(&paths, operation)?;
                }
                return Err(error);
            }
        }
    }

    let mut refreshed_direct = false;
    let mut completed = false;
    let mut name_hints = NameHints::default();
    for _ in 0..128 {
        if let Some(operation) = operation {
            if let Err(error) = operation.check_cancelled() {
                finish_transfer_error(&transfer, &error, metadata.committed_bytes);
                drop(part_file);
                cleanup_unless_preserved(&paths, Some(operation))?;
                return Err(error);
            }
        }
        let range = RangeRequest {
            offset: metadata.committed_bytes,
            validator: metadata.validator(),
        };
        let transport = lease
            .transport()
            .ok_or_else(|| CoreError::new("internal_error", "直链缓存缺少下载会话", false))?;
        let control = transfer
            .as_ref()
            .map(|(control, worker)| (control.as_ref(), *worker));
        let mut record_validator = |validator: &EntityValidator, action: RangeResponseAction| {
            if action != RangeResponseAction::Append {
                metadata.committed_bytes = 0;
            }
            metadata.set_validator(validator);
            paths.write_metadata_atomic(&metadata, source_id, &canonical_share_url)
        };
        let result = transport.download_guarded_range_to_with_agent(
            lease.direct_url(),
            &canonical_share_url,
            &mut part_file,
            &range,
            lease.user_agent(),
            operation,
            control,
            &mut record_validator,
        );
        match result {
            Ok(result) => {
                metadata.committed_bytes = result.committed_bytes;
                metadata.set_validator(&result.validator);
                paths.write_metadata_atomic(&metadata, source_id, &canonical_share_url)?;
                name_hints.record(&result);
                publish_transfer_progress(&transfer, result.committed_bytes, result.total_bytes);
                if result
                    .total_bytes
                    .is_none_or(|total| result.committed_bytes == total)
                {
                    completed = true;
                    break;
                }
                if result.response_bytes == 0 {
                    let error = CoreError::new("range_invalid", "Range 下载未取得进展", true);
                    finish_transfer_error(&transfer, &error, metadata.committed_bytes);
                    return Err(error);
                }
            }
            Err(error) => {
                part_file.sync_all()?;
                metadata.committed_bytes = part_file.metadata()?.len();
                paths.write_metadata_atomic(&metadata, source_id, &canonical_share_url)?;

                if error.code == "transfer_paused" {
                    if let Some((control, worker)) = transfer.as_mut() {
                        control.acknowledge_paused(*worker, metadata.committed_bytes)?;

                        let resumed = wait_for_resume(control, operation).and_then(|resumed| {
                            activate_transfer(control, resumed, operation, metadata.committed_bytes)
                        });
                        match resumed {
                            Ok(resumed) => *worker = resumed,
                            Err(error) => {
                                finish_transfer_error(&transfer, &error, metadata.committed_bytes);
                                if error.code == "cancelled" {
                                    drop(part_file);
                                    cleanup_unless_preserved(&paths, operation)?;
                                }
                                return Err(error);
                            }
                        }
                        continue;
                    }
                }

                if error.code == "cancelled" {
                    finish_transfer_error(&transfer, &error, metadata.committed_bytes);
                    drop(part_file);
                    cleanup_unless_preserved(&paths, operation)?;
                    return Err(error);
                }
                let invalidates_direct = matches!(
                    error.code,
                    "direct_link_stale" | "entity_changed" | "unexpected_payload"
                );
                if invalidates_direct && !refreshed_direct {
                    direct_link::process_cache().invalidate(&lease);
                    refreshed_direct = true;
                    if error.code == "entity_changed" {
                        part_file.set_len(0)?;
                        metadata = TransferMetadata::new(
                            source_id,
                            &canonical_share_url,
                            file_name.clone(),
                            0,
                            0,
                        );
                        paths.write_metadata_atomic(&metadata, source_id, &canonical_share_url)?;
                        publish_transfer_progress(&transfer, 0, None);
                    }
                    lease = match resolve_cached(
                        source_id,
                        &canonical_share_url,
                        password,
                        &policy,
                        exchange_delays,
                        operation,
                    ) {
                        Ok(lease) => lease,
                        Err(error) => {
                            finish_transfer_error(&transfer, &error, metadata.committed_bytes);
                            if error.code == "cancelled" {
                                drop(part_file);
                                cleanup_unless_preserved(&paths, operation)?;
                            }
                            return Err(error);
                        }
                    };
                    if lease.file_name() != file_name {
                        let error = CoreError::new(
                            "entity_changed",
                            "刷新直链后文件名发生变化，请重新开始下载",
                            true,
                        );
                        finish_transfer_error(&transfer, &error, metadata.committed_bytes);
                        return Err(error);
                    }
                    continue;
                }
                finish_transfer_error(&transfer, &error, metadata.committed_bytes);
                return Err(error);
            }
        }
    }
    if !completed {
        let error = CoreError::new("range_invalid", "Range 分段次数超过安全上限", true);
        finish_transfer_error(&transfer, &error, metadata.committed_bytes);
        return Err(error);
    }

    if let Some(operation) = operation {
        if let Err(error) = operation.check_cancelled() {
            finish_transfer_error(&transfer, &error, metadata.committed_bytes);
            drop(part_file);
            cleanup_unless_preserved(&paths, Some(operation))?;
            return Err(error);
        }
    }
    part_file.sync_all()?;
    paths.verify_part_before_publish()?;
    drop(part_file);
    let final_file_name = filename::resolve_download_file_name(
        &file_name,
        name_hints.content_disposition.as_deref(),
        name_hints.final_url.as_deref(),
        name_hints.content_type.as_deref(),
    );
    let final_path = if final_file_name == file_name {
        final_path
    } else {
        // The transfer slot is keyed by the lease name so the resume metadata
        // and part file always describe the same identity; only the published
        // path uses the server-provided name.
        let renamed = directory.join(&final_file_name);
        if renamed.exists() {
            cleanup_cancelled_transfer(&paths)?;
            let error = already_exists();
            finish_transfer_error(&transfer, &error, metadata.committed_bytes);
            return Err(error);
        }
        renamed
    };
    publish_no_clobber(&paths.part, &final_path)?;
    paths.remove_metadata()?;
    paths.remove_container()?;
    if let Some(operation) = operation {
        operation.complete_unit(0);
    }
    finish_transfer_success(&transfer, metadata.committed_bytes);
    let path = final_path
        .to_str()
        .ok_or_else(|| CoreError::invalid("下载目录必须是有效的 UTF-8 路径"))?
        .to_owned();
    Ok(LibraryDownloadResult {
        path,
        file_name: final_file_name,
        bytes_written: metadata.committed_bytes,
    })
}

#[derive(Default)]
struct NameHints {
    content_disposition: Option<String>,
    content_type: Option<String>,
    final_url: Option<String>,
}

impl NameHints {
    fn record(&mut self, result: &RangeTransferResult) {
        if result.content_disposition.is_some() {
            self.content_disposition.clone_from(&result.content_disposition);
        }
        if result.content_type.is_some() {
            self.content_type.clone_from(&result.content_type);
        }
        if !result.final_url.is_empty() {
            self.final_url = Some(result.final_url.clone());
        }
    }
}

type ActiveTransfer = Option<(Arc<TransferControl>, WorkerLease)>;

fn begin_transfer(operation: Option<&OperationHandle>) -> CoreResult<ActiveTransfer> {
    let Some(operation) = operation else {
        return Ok(None);
    };
    let control = process_transfers().start(operation.operation_id())?;
    let worker = control.begin_resolution()?;

    Ok(Some((control, worker)))
}

fn activate_transfer(
    control: &TransferControl,
    mut worker: WorkerLease,
    operation: Option<&OperationHandle>,
    committed_bytes: u64,
) -> CoreResult<WorkerLease> {
    loop {
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        match control.directive(worker) {
            WorkerDirective::Continue => {
                if control.begin_downloading(worker)? {
                    return Ok(worker);
                }
                match control.status().state {
                    TransferState::Downloading => return Ok(worker),
                    TransferState::Queued => {
                        worker = control.begin_resolution()?;
                    }
                    TransferState::Pausing | TransferState::Paused => {
                        if control.status().state == TransferState::Pausing {
                            control.acknowledge_paused(worker, committed_bytes)?;
                        }

                        worker = wait_for_resume(control, operation)?;
                    }
                    TransferState::Cancelling | TransferState::Cancelled => {
                        return Err(CoreError::cancelled());
                    }
                    TransferState::Succeeded | TransferState::Failed => {
                        return Err(CoreError::new(
                            "transfer_state",
                            "下载任务已进入终态",
                            false,
                        ));
                    }
                    TransferState::Resolving => {}
                }
            }
            WorkerDirective::Pause => {
                control.acknowledge_paused(worker, committed_bytes)?;

                worker = wait_for_resume(control, operation)?;
            }
            WorkerDirective::Cancel => {
                control.acknowledge_cancelled(worker, committed_bytes)?;

                return Err(CoreError::cancelled());
            }
            WorkerDirective::Stale => {
                worker = wait_for_resume(control, operation)?;
            }
        }
    }
}

fn wait_for_resume(
    control: &TransferControl,
    operation: Option<&OperationHandle>,
) -> CoreResult<WorkerLease> {
    loop {
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        match control.status().state {
            TransferState::Queued => {
                let worker = control.begin_resolution()?;

                return Ok(worker);
            }
            TransferState::Pausing | TransferState::Paused => {
                wait_cooperatively(Duration::from_millis(25), operation, None)?;
            }
            TransferState::Cancelling | TransferState::Cancelled => {
                return Err(CoreError::cancelled());
            }
            TransferState::Succeeded | TransferState::Failed => {
                return Err(CoreError::new(
                    "transfer_state",
                    "下载任务已进入终态",
                    false,
                ));
            }
            TransferState::Resolving | TransferState::Downloading => {
                return Err(CoreError::new(
                    "transfer_state",
                    "下载任务恢复状态与当前工作线程不一致",
                    false,
                ));
            }
        }
    }
}

fn publish_transfer_progress(
    transfer: &ActiveTransfer,
    committed_bytes: u64,
    total_bytes: Option<u64>,
) {
    if let Some((control, worker)) = transfer {
        if control.publish_progress(*worker, committed_bytes, total_bytes) {}
    }
}

fn finish_transfer_success(transfer: &ActiveTransfer, committed_bytes: u64) {
    if let Some((control, worker)) = transfer {
        if control.finish_success(*worker, committed_bytes) {}
    }
}

fn finish_transfer_error(transfer: &ActiveTransfer, error: &CoreError, committed_bytes: u64) {
    let Some((control, worker)) = transfer else {
        return;
    };
    if error.code == "cancelled" {
        let status = control.request_cancel();

        if status.state == TransferState::Cancelling {
            match control.acknowledge_cancelled(*worker, committed_bytes) {
                Ok(_) => {}
                Err(control_error) => {
                    control.finish_failure(*worker, control_error.code);
                }
            }
        }
        return;
    }
    if control.finish_failure(*worker, error.code) {}
}

fn cleanup_unless_preserved(
    paths: &TransferPaths,
    operation: Option<&OperationHandle>,
) -> CoreResult<()> {
    if operation.is_some_and(OperationHandle::preserve_partial) {
        return Ok(());
    }
    cleanup_cancelled_transfer(paths)
}

fn cleanup_cancelled_transfer(paths: &TransferPaths) -> CoreResult<()> {
    let part_result = match fs::remove_file(&paths.part) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(CoreError::io(error)),
    };
    let metadata_result = paths.remove_metadata();
    part_result?;
    metadata_result?;
    paths.remove_container()
}

fn resolve_cached(
    source_id: &str,
    canonical_share_url: &str,
    password: &str,
    policy: &SecurityPolicy,
    exchange_delays: resolve::DirectExchangeDelays,
    operation: Option<&OperationHandle>,
) -> CoreResult<DirectLinkLease> {
    direct_link::process_cache().resolve(canonical_share_url, password, policy, |share_url| {
        let (transport, resolved, agent) = resolve::resolve_with_transport(
            source_id,
            share_url,
            password,
            policy.clone(),
            exchange_delays,
            operation,
        )?;
        ResolvedDirectLink::with_transport_and_agent(
            resolved.url,
            resolved.file_name,
            Arc::new(transport),
            agent,
        )
    })
}

pub(crate) fn validate_destination_directory(value: &str) -> CoreResult<PathBuf> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(CoreError::invalid("destinationDirectory 格式无效"));
    }
    let directory = PathBuf::from(value);
    if !directory.is_absolute() {
        return Err(CoreError::invalid("destinationDirectory 必须是绝对路径"));
    }
    if directory.exists() && !directory.is_dir() {
        return Err(CoreError::invalid("destinationDirectory 不是目录"));
    }
    fs::create_dir_all(&directory)?;
    Ok(directory)
}

#[cfg(any(target_os = "android", target_os = "linux"))]
fn publish_no_clobber(part_path: &Path, final_path: &Path) -> CoreResult<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let source = CString::new(part_path.as_os_str().as_bytes())
        .map_err(|_| CoreError::invalid("下载临时路径格式无效"))?;
    let destination = CString::new(final_path.as_os_str().as_bytes())
        .map_err(|_| CoreError::invalid("下载目标路径格式无效"))?;
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        let error = std::io::Error::last_os_error();
        if matches!(
            error.raw_os_error(),
            Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
        ) {
            publish_via_hard_link_no_clobber(part_path, final_path)
        } else {
            Err(map_publish_error(final_path, error))
        }
    }
}

#[cfg(target_os = "windows")]
fn publish_no_clobber(part_path: &Path, final_path: &Path) -> CoreResult<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileW;

    let source = part_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let destination = final_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let result = unsafe { MoveFileW(source.as_ptr(), destination.as_ptr()) };
    if result != 0 {
        Ok(())
    } else {
        let error = std::io::Error::last_os_error();
        if final_path.exists() {
            Err(already_exists())
        } else {
            Err(CoreError::io(error))
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "linux", target_os = "windows")))]
fn publish_no_clobber(part_path: &Path, final_path: &Path) -> CoreResult<()> {
    publish_via_hard_link_no_clobber(part_path, final_path)
}

#[cfg(any(not(target_os = "windows"), test))]
fn publish_via_hard_link_no_clobber(part_path: &Path, final_path: &Path) -> CoreResult<()> {
    fs::hard_link(part_path, final_path).map_err(|error| {
        if final_path.exists() {
            already_exists()
        } else if error.kind() == std::io::ErrorKind::Unsupported
            || error.kind() == std::io::ErrorKind::PermissionDenied
            || matches!(
                error.raw_os_error(),
                Some(libc::ENOSYS)
                    | Some(libc::EINVAL)
                    | Some(libc::EOPNOTSUPP)
                    | Some(libc::EPERM)
            )
        {
            CoreError::new(
                "atomic_publish_unsupported",
                "下载目录不支持安全原子落盘，请更换保存目录",
                false,
            )
        } else {
            CoreError::io(error)
        }
    })?;
    if let Err(error) = fs::remove_file(part_path) {
        let _ = fs::remove_file(final_path);
        return Err(CoreError::io(error));
    }
    Ok(())
}

#[cfg(any(target_os = "android", target_os = "linux"))]
fn map_publish_error(final_path: &Path, error: std::io::Error) -> CoreError {
    if error.kind() == std::io::ErrorKind::AlreadyExists || final_path.exists() {
        already_exists()
    } else {
        CoreError::io(error)
    }
}

fn already_exists() -> CoreError {
    CoreError::new("already_exists", "目标文件已存在", false)
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{mpsc, Arc},
        thread,
        time::{Duration, Instant},
    };

    use super::*;

    #[test]
    fn test_destination_directory_must_be_absolute_and_directory_shaped() {
        assert!(validate_destination_directory("relative/downloads").is_err());
        assert!(validate_destination_directory("").is_err());

        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("not-a-directory");
        fs::write(&file, b"data").unwrap();
        assert!(validate_destination_directory(file.to_str().unwrap()).is_err());
    }

    #[test]
    fn test_publish_no_clobber_never_overwrites_existing_file() {
        let directory = tempfile::tempdir().unwrap();
        let part = directory.path().join(".payload.part");
        let destination = directory.path().join("payload.apk");
        fs::write(&part, b"new").unwrap();
        fs::write(&destination, b"existing").unwrap();

        let error = publish_no_clobber(&part, &destination).unwrap_err();

        assert_eq!(error.code, "already_exists");
        assert_eq!(fs::read(destination).unwrap(), b"existing");
        assert_eq!(fs::read(part).unwrap(), b"new");
    }

    #[test]
    fn test_hard_link_fallback_is_atomic_no_clobber_and_removes_part() {
        let directory = tempfile::tempdir().unwrap();
        let part = directory.path().join(".payload.part");
        let destination = directory.path().join("payload.apk");
        fs::write(&part, b"complete payload").unwrap();

        publish_via_hard_link_no_clobber(&part, &destination).unwrap();

        assert!(!part.exists());
        assert_eq!(fs::read(destination).unwrap(), b"complete payload");
    }

    #[test]
    fn test_hard_link_fallback_reports_already_exists_without_overwrite() {
        let directory = tempfile::tempdir().unwrap();
        let part = directory.path().join(".payload.part");
        let destination = directory.path().join("payload.apk");
        fs::write(&part, b"new").unwrap();
        fs::write(&destination, b"existing").unwrap();

        let error = publish_via_hard_link_no_clobber(&part, &destination).unwrap_err();

        assert_eq!(error.code, "already_exists");
        assert_eq!(fs::read(destination).unwrap(), b"existing");
        assert_eq!(fs::read(part).unwrap(), b"new");
    }

    #[test]
    fn test_download_cancellation_interrupts_stalled_resolution_before_part_creation() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (accepted_tx, accepted_rx) = mpsc::sync_channel(1);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request);
            accepted_tx.send(()).unwrap();
            thread::sleep(Duration::from_millis(700));
        });
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().to_string_lossy().into_owned();
        let operation_id = "library-download-resolve-cancel-test";
        let operation = crate::operation::begin(
            Some(operation_id),
            crate::operation::OperationKind::Download,
        )
        .unwrap()
        .unwrap();
        let worker_operation = operation.clone();
        let worker_origin = origin.clone();
        let worker = thread::spawn(move || {
            download(
                "source-one",
                &format!("{worker_origin}/share"),
                "",
                &destination,
                SecurityPolicy::Test {
                    origin: worker_origin,
                },
                resolve::DirectExchangeDelays::ZERO,
                Some(&worker_operation),
            )
        });
        accepted_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let started = Instant::now();
        let response: serde_json::Value = serde_json::from_str(&crate::dispatch::dispatch_json(
            &serde_json::json!({"op":"operation_cancel", "operationId":operation_id}).to_string(),
        ))
        .unwrap();
        assert_eq!(response["ok"], true);

        let error = worker.join().unwrap().unwrap_err();
        assert_eq!(error.code, "cancelled");
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(directory.path().read_dir().unwrap().count(), 0);
        operation.finish_cancelled();
        crate::operation::forget(operation_id).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn test_download_cancellation_after_part_creation_removes_part_and_metadata() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (body_started_tx, body_started_rx) = mpsc::sync_channel(1);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let count = stream.read(&mut request).unwrap();
            assert!(String::from_utf8_lossy(&request[..count]).starts_with("GET /cancel.apk "));
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            stream.write_all(&vec![b'x'; 600]).unwrap();
            stream.flush().unwrap();
            body_started_tx.send(()).unwrap();
            thread::sleep(Duration::from_millis(700));
        });
        let policy = SecurityPolicy::Test {
            origin: origin.clone(),
        };
        let share_url = format!("{origin}/cancel-share");
        let transport =
            Arc::new(super::super::session::LibraryTransport::for_test(origin.clone()).unwrap());
        direct_link::process_cache()
            .resolve(&share_url, "", &policy, |_| {
                ResolvedDirectLink::with_transport_and_agent(
                    format!("{origin}/cancel.apk"),
                    "cancel.apk".to_owned(),
                    transport,
                    super::super::network_profile::UserAgentProfile::MobileChrome,
                )
            })
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().to_string_lossy().into_owned();
        let operation_id = "library-download-body-cancel-test";
        let operation = crate::operation::begin(
            Some(operation_id),
            crate::operation::OperationKind::Download,
        )
        .unwrap()
        .unwrap();
        let worker_operation = operation.clone();
        let worker = thread::spawn(move || {
            download(
                "cancel-source",
                &share_url,
                "",
                &destination,
                policy,
                resolve::DirectExchangeDelays::ZERO,
                Some(&worker_operation),
            )
        });
        body_started_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        let transfer_paths = TransferPaths::for_target(directory.path(), "cancel.apk").unwrap();
        assert!(transfer_paths.part.exists());
        assert!(transfer_paths.metadata.exists());
        let started = Instant::now();
        let response: serde_json::Value = serde_json::from_str(&crate::dispatch::dispatch_json(
            &serde_json::json!({"op":"operation_cancel", "operationId":operation_id}).to_string(),
        ))
        .unwrap();
        assert_eq!(response["ok"], true);

        let error = worker.join().unwrap().unwrap_err();
        assert_eq!(error.code, "cancelled");
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(directory.path().read_dir().unwrap().count(), 0);
        operation.finish_cancelled();
        crate::operation::forget(operation_id).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn test_download_resumes_deterministic_part_with_range_and_cleans_metadata() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let count = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..count]).to_ascii_lowercase();
            assert!(request.starts_with("get /file/resume.apk "));
            assert!(request.contains("range: bytes=4-"));
            assert!(request.contains("if-range: \"v1\""));
            stream
                .write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-9/10\r\nContent-Length: 6\r\nETag: \"v1\"\r\nConnection: close\r\n\r\nefghij",
                )
                .unwrap();
        });
        let policy = SecurityPolicy::Test {
            origin: origin.clone(),
        };
        let share_url = format!("{origin}/share");
        let transport =
            Arc::new(super::super::session::LibraryTransport::for_test(origin.clone()).unwrap());
        direct_link::process_cache()
            .resolve(&share_url, "", &policy, |_| {
                ResolvedDirectLink::with_transport_and_agent(
                    format!("{origin}/file/resume.apk"),
                    "resume.apk".to_owned(),
                    transport,
                    super::super::network_profile::UserAgentProfile::MobileChrome,
                )
            })
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let canonical = normalize_public_share_url(&share_url, &policy).unwrap();
        let paths = TransferPaths::for_target(directory.path(), "resume.apk").unwrap();
        let mut part = paths.open_part().unwrap();
        part.write_all(b"abcd").unwrap();
        part.sync_all().unwrap();
        drop(part);
        let mut metadata =
            TransferMetadata::new("resume-source", &canonical, "resume.apk".to_owned(), 0, 0);
        metadata.committed_bytes = 4;
        metadata.total_bytes = Some(10);
        metadata.etag = Some("\"v1\"".to_owned());
        paths
            .write_metadata_atomic(&metadata, "resume-source", &canonical)
            .unwrap();

        let result = download(
            "resume-source",
            &share_url,
            "",
            directory.path().to_str().unwrap(),
            policy,
            resolve::DirectExchangeDelays::ZERO,
            None,
        )
        .unwrap();

        assert_eq!(result.bytes_written, 10);
        assert_eq!(
            fs::read(directory.path().join("resume.apk")).unwrap(),
            b"abcdefghij"
        );
        assert!(!paths.part.exists());
        assert!(!paths.metadata.exists());
        server.join().unwrap();
    }

    #[test]
    fn test_download_shutdown_preserves_committed_part_and_retries_with_range() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let server = thread::spawn(move || {
            for index in 0..3 {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(5))
                        }
                        Err(error) => panic!("fixture accept: {error}"),
                    }
                };
                // Windows accepts inherit the listener's non-blocking mode.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = [0_u8; 4096];
                let count = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..count]).to_ascii_lowercase();
                if index == 0 {
                    stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-599/1024\r\nContent-Length: 600\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n").unwrap();
                    stream.write_all(&vec![b'x'; 600]).unwrap();
                } else {
                    assert!(request.contains("range: bytes=600-"));
                    assert!(request.contains("if-range: \"v1\""));
                    stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 600-1023/1024\r\nContent-Length: 424\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n").unwrap();
                    if index == 1 {
                        stream.flush().unwrap();
                        started_tx.send(()).unwrap();
                        thread::sleep(Duration::from_millis(700));
                    } else {
                        stream.write_all(&vec![b'y'; 424]).unwrap();
                    }
                }
            }
        });
        let policy = SecurityPolicy::Test {
            origin: origin.clone(),
        };
        let share_url = format!("{origin}/shutdown-share");
        let transport =
            Arc::new(super::super::session::LibraryTransport::for_test(origin.clone()).unwrap());
        direct_link::process_cache()
            .resolve(&share_url, "", &policy, |_| {
                ResolvedDirectLink::with_transport_and_agent(
                    format!("{origin}/shutdown.apk"),
                    "shutdown.apk".to_owned(),
                    transport,
                    super::super::network_profile::UserAgentProfile::MobileChrome,
                )
            })
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().to_str().unwrap().to_owned();
        let operation_id = "library-download-preserve-test";
        let operation = crate::operation::begin(
            Some(operation_id),
            crate::operation::OperationKind::Download,
        )
        .unwrap()
        .unwrap();
        let worker_operation = operation.clone();
        let worker_share = share_url.clone();
        let worker_policy = policy.clone();
        let worker_destination = destination.clone();
        let worker = thread::spawn(move || {
            download(
                "preserve-source",
                &worker_share,
                "",
                &worker_destination,
                worker_policy,
                resolve::DirectExchangeDelays::ZERO,
                Some(&worker_operation),
            )
        });
        started_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let response: serde_json::Value = serde_json::from_str(&crate::dispatch::dispatch_json(
            &serde_json::json!({"op":"operation_cancel", "operationId":operation_id, "preservePartial":true}).to_string(),
        )).unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(worker.join().unwrap().unwrap_err().code, "cancelled");
        let paths = TransferPaths::for_target(directory.path(), "shutdown.apk").unwrap();
        assert_eq!(fs::metadata(&paths.part).unwrap().len(), 600);
        assert!(paths.metadata.exists());
        operation.finish_cancelled();
        crate::operation::forget(operation_id).unwrap();
        let resumed = crate::operation::begin(
            Some("library-download-preserve-retry"),
            crate::operation::OperationKind::Download,
        )
        .unwrap()
        .unwrap();
        let result = download(
            "preserve-source",
            &share_url,
            "",
            &destination,
            policy,
            resolve::DirectExchangeDelays::ZERO,
            Some(&resumed),
        )
        .unwrap();
        assert_eq!(result.bytes_written, 1024);
        assert_eq!(
            fs::read(directory.path().join("shutdown.apk")).unwrap(),
            [vec![b'x'; 600], vec![b'y'; 424]].concat()
        );
        resumed.finish_success();
        crate::operation::forget("library-download-preserve-retry").unwrap();
        server.join().unwrap();
    }

    fn assert_mid_body_shutdown_retry(with_validator: bool) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let server = thread::spawn(move || {
            for index in 0..2 {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(5))
                        }
                        Err(error) => panic!("fixture accept: {error}"),
                    }
                };
                // Windows accepts inherit the listener's non-blocking mode.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = [0_u8; 4096];
                let count = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..count]).to_ascii_lowercase();
                if index == 0 {
                    let etag = if with_validator {
                        "ETag: \"v1\"\r\n"
                    } else {
                        ""
                    };
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 1024\r\n{etag}Connection: close\r\n\r\n").unwrap();
                    stream.write_all(&vec![b'x'; 600]).unwrap();
                    stream.flush().unwrap();
                    started_tx.send(()).unwrap();
                    let _ = release_rx.recv_timeout(Duration::from_secs(5));
                } else if with_validator {
                    assert!(request.contains("range: bytes=600-"));
                    assert!(request.contains("if-range: \"v1\""));
                    stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 600-1023/1024\r\nContent-Length: 424\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n").unwrap();
                    stream.write_all(&vec![b'y'; 424]).unwrap();
                } else {
                    assert!(!request.contains("range: bytes="));
                    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n").unwrap();
                    stream
                        .write_all(&[vec![b'x'; 600], vec![b'y'; 424]].concat())
                        .unwrap();
                }
            }
        });
        let policy = SecurityPolicy::Test {
            origin: origin.clone(),
        };
        let share_url = format!("{origin}/mid-body-share");
        let transport =
            Arc::new(super::super::session::LibraryTransport::for_test(origin.clone()).unwrap());
        direct_link::process_cache()
            .resolve(&share_url, "", &policy, |_| {
                ResolvedDirectLink::with_transport_and_agent(
                    format!("{origin}/mid-body.apk"),
                    "mid-body.apk".to_owned(),
                    transport,
                    super::super::network_profile::UserAgentProfile::MobileChrome,
                )
            })
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().to_str().unwrap().to_owned();
        let operation_id = if with_validator {
            "mid-body-etag"
        } else {
            "mid-body-no-validator"
        };
        let retry_id = if with_validator {
            "mid-body-etag-retry"
        } else {
            "mid-body-no-validator-retry"
        };
        let operation = crate::operation::begin(
            Some(operation_id),
            crate::operation::OperationKind::Download,
        )
        .unwrap()
        .unwrap();
        let worker_operation = operation.clone();
        let worker_share = share_url.clone();
        let worker_policy = policy.clone();
        let worker_destination = destination.clone();
        let (finished_tx, finished_rx) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let result = download(
                "mid-body-source",
                &worker_share,
                "",
                &worker_destination,
                worker_policy,
                resolve::DirectExchangeDelays::ZERO,
                Some(&worker_operation),
            );
            let _ = finished_tx.send(result);
        });
        started_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while operation.status().bytes_transferred < 600 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(operation.status().bytes_transferred, 600);
        let response: serde_json::Value = serde_json::from_str(&crate::dispatch::dispatch_json(
            &serde_json::json!({"op":"operation_cancel", "operationId":operation_id, "preservePartial":true}).to_string(),
        )).unwrap();
        assert_eq!(response["ok"], true);
        let result = finished_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(result.unwrap_err().code, "cancelled");
        if with_validator {
            let paths = TransferPaths::for_target(directory.path(), "mid-body.apk").unwrap();
            assert!(paths.part.exists());
        }
        operation.finish_cancelled();
        crate::operation::forget(operation_id).unwrap();
        let retry =
            crate::operation::begin(Some(retry_id), crate::operation::OperationKind::Download)
                .unwrap()
                .unwrap();
        let result = download(
            "mid-body-source",
            &share_url,
            "",
            &destination,
            policy,
            resolve::DirectExchangeDelays::ZERO,
            Some(&retry),
        )
        .unwrap();
        assert_eq!(result.bytes_written, 1024);
        assert_eq!(
            fs::read(directory.path().join("mid-body.apk")).unwrap(),
            [vec![b'x'; 600], vec![b'y'; 424]].concat()
        );
        retry.finish_success();
        crate::operation::forget(retry_id).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn test_download_mid_body_shutdown_preserves_etag_for_resume() {
        assert_mid_body_shutdown_retry(true);
    }

    #[test]
    fn test_download_mid_body_shutdown_without_validator_restarts() {
        assert_mid_body_shutdown_retry(false);
    }

    #[test]
    fn test_download_preserve_partial_rejects_non_download_operation() {
        let id = "preserve-non-download-test";
        let operation =
            crate::operation::begin(Some(id), crate::operation::OperationKind::LibrarySearch)
                .unwrap()
                .unwrap();
        let response: serde_json::Value = serde_json::from_str(&crate::dispatch::dispatch_json(
            &serde_json::json!({"op":"operation_cancel", "operationId":id, "preservePartial":true})
                .to_string(),
        ))
        .unwrap();
        assert_eq!(response["ok"], false);
        assert!(operation.check_cancelled().is_ok());
        crate::operation::cancel_with_preserve(id, false).unwrap();
        operation.finish_cancelled();
        crate::operation::forget(id).unwrap();
    }

    #[test]
    fn test_download_invalidates_stale_cached_direct_link_and_resolves_once_fresh() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server_origin = origin.clone();
        let server = thread::spawn(move || {
            for index in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 4096];
                let count = stream.read(&mut request).unwrap();
                let request_text = String::from_utf8_lossy(&request[..count]);
                let body = match index {
                    0 => {
                        assert!(request_text.starts_with("GET /stale "));
                        stream
                            .write_all(
                                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .unwrap();
                        continue;
                    }
                    1 => {
                        assert!(request_text.starts_with("GET /share "));
                        r#"<title>fresh.apk - 蓝奏云</title><script>var ajaxdata='sig';</script>"#
                            .to_owned()
                    }
                    2 => {
                        assert!(request_text.starts_with("POST /ajaxm.php "));
                        format!(r#"{{"zt":1,"url":"{server_origin}/file/fresh.apk"}}"#)
                    }
                    _ => {
                        assert!(request_text.starts_with("GET /file/fresh.apk "));
                        "payload".to_owned()
                    }
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let policy = SecurityPolicy::Test {
            origin: origin.clone(),
        };
        let share_url = format!("{origin}/share");
        let transport =
            Arc::new(super::super::session::LibraryTransport::for_test(origin.clone()).unwrap());
        direct_link::process_cache()
            .resolve(&share_url, "", &policy, |_| {
                ResolvedDirectLink::with_transport_and_agent(
                    format!("{origin}/stale"),
                    "fresh.apk".to_owned(),
                    transport,
                    super::super::network_profile::UserAgentProfile::MobileChrome,
                )
            })
            .unwrap();
        let directory = tempfile::tempdir().unwrap();

        let result = download(
            "stale-source",
            &share_url,
            "",
            directory.path().to_str().unwrap(),
            policy,
            resolve::DirectExchangeDelays::ZERO,
            None,
        )
        .unwrap();

        assert_eq!(result.bytes_written, 7);
        assert_eq!(
            fs::read(directory.path().join("fresh.apk")).unwrap(),
            b"payload"
        );
        assert_eq!(directory.path().read_dir().unwrap().count(), 1);
        server.join().unwrap();
    }

    #[test]
    fn test_download_uses_server_file_name_and_cleans_lease_slot() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server_origin = origin.clone();
        let server = thread::spawn(move || {
            for index in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 4096];
                let count = stream.read(&mut request).unwrap();
                let request_text = String::from_utf8_lossy(&request[..count]);
                let (headers, body) = match index {
                    0 => {
                        assert!(request_text.starts_with("GET /named-share "));
                        (
                            String::from("Content-Type: text/html\r\n"),
                            r#"<title>lease.apk - 蓝奏云</title><script>var ajaxdata='sig';</script>"#
                                .to_owned(),
                        )
                    }
                    1 => {
                        assert!(request_text.starts_with("POST /ajaxm.php "));
                        (
                            String::from("Content-Type: application/json\r\n"),
                            format!(r#"{{"zt":1,"url":"{server_origin}/file/token"}}"#),
                        )
                    }
                    _ => {
                        assert!(request_text.starts_with("GET /file/token "));
                        (
                            "Content-Type: application/vnd.android.package-archive\r\nContent-Disposition: attachment; filename=\"fallback.apk\"; filename*=UTF-8''%E6%9C%80%E7%BB%88.apk\r\n".to_owned(),
                            "payload".to_owned(),
                        )
                    }
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let policy = SecurityPolicy::Test {
            origin: origin.clone(),
        };
        let directory = tempfile::tempdir().unwrap();

        let result = download(
            "named-source",
            &format!("{origin}/named-share"),
            "",
            directory.path().to_str().unwrap(),
            policy,
            resolve::DirectExchangeDelays::ZERO,
            None,
        )
        .unwrap();

        assert_eq!(result.file_name, "最终.apk");
        assert_eq!(result.path, directory.path().join("最终.apk").to_str().unwrap());
        assert_eq!(
            fs::read(directory.path().join("最终.apk")).unwrap(),
            b"payload"
        );
        assert!(!directory
            .path()
            .join(".lanzouyou-transfers")
            .join("lease.apk")
            .join("part")
            .exists());
        assert_eq!(directory.path().read_dir().unwrap().count(), 1);
        server.join().unwrap();
    }

    #[test]
    fn test_download_passes_access_code_to_direct_link_resolution() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server_origin = origin.clone();
        let server = thread::spawn(move || {
            for index in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 4096];
                let count = stream.read(&mut request).unwrap();
                let request_text = String::from_utf8_lossy(&request[..count]);
                let (headers, body) = match index {
                    0 => {
                        assert!(request_text.starts_with("GET /pw-share "));
                        (
                            String::from("Content-Type: text/html\r\n"),
                            r#"<title>pw.apk - 蓝奏云</title><script>var ajaxdata='sig';</script>"#
                                .to_owned(),
                        )
                    }
                    1 => {
                        assert!(request_text.starts_with("POST /ajaxm.php "));
                        let request_body = request_text
                            .split_once("\r\n\r\n")
                            .map(|(_, body)| body)
                            .unwrap_or_default();
                        assert!(request_body.contains("p=secret"));
                        (
                            String::from("Content-Type: application/json\r\n"),
                            format!(r#"{{"zt":1,"url":"{server_origin}/file/pw.apk"}}"#),
                        )
                    }
                    _ => {
                        assert!(request_text.starts_with("GET /file/pw.apk "));
                        (
                            String::from("Content-Type: application/octet-stream\r\n"),
                            "payload".to_owned(),
                        )
                    }
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let policy = SecurityPolicy::Test {
            origin: origin.clone(),
        };
        let directory = tempfile::tempdir().unwrap();

        let result = download(
            "pw-source",
            &format!("{origin}/pw-share"),
            "secret",
            directory.path().to_str().unwrap(),
            policy,
            resolve::DirectExchangeDelays::ZERO,
            None,
        )
        .unwrap();

        assert_eq!(result.file_name, "pw.apk");
        assert_eq!(
            fs::read(directory.path().join("pw.apk")).unwrap(),
            b"payload"
        );
        server.join().unwrap();
    }
}
