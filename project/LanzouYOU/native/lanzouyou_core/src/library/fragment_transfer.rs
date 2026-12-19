use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
};

use serde::Serialize;
use serde_json::{json, Value};

use crate::{
    error::{CoreError, CoreResult},
    fragment::{create_temp_root, parse_part_links, reassemble_parts, FragmentLinkSet},
    operation::OperationHandle,
};

use super::LibraryService;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ResolvedPart {
    index: usize,
    share_url: String,
    direct_url: String,
    file_name: String,
}

#[derive(Clone, Debug)]
struct DownloadedPart {
    index: usize,
    path: PathBuf,
    bytes: u64,
}

pub(crate) fn inspect(text: &str) -> CoreResult<Value> {
    let set = parse_part_links(text)?;
    Ok(json!({
        "version": set.manifest.version,
        "mode": set.manifest.mode.as_str(),
        "originalName": set.manifest.original_name,
        "originalBytes": set.manifest.original_bytes,
        "partCount": set.manifest.part_count,
        "binaryWidth": set.manifest.binary_width,
        "archiveInput": set.manifest.archive_input,
        "parts": set.parts.iter().map(|part| json!({
            "index": part.index,
            "shareUrl": part.share_url,
        })).collect::<Vec<_>>(),
    }))
}

pub(crate) fn resolve_all(service: &LibraryService, text: &str) -> CoreResult<Value> {
    let set = parse_part_links(text)?;
    let queue = Mutex::new(VecDeque::from(set.parts.clone()));
    let output = Mutex::new(Vec::<ResolvedPart>::with_capacity(set.parts.len()));
    let first_error = Mutex::new(None::<CoreError>);
    let stop = AtomicBool::new(false);
    let workers = crate::parallelism::network_workers(set.parts.len());

    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let part = {
                    let mut queue = recover_lock(&queue);
                    queue.pop_front()
                };
                let Some(part) = part else {
                    break;
                };
                match service.resolve(
                    format!("fragment:{}", part.index),
                    part.share_url.clone(),
                    String::new(),
                    None,
                ) {
                    Ok(resolved) => recover_lock(&output).push(ResolvedPart {
                        index: part.index,
                        share_url: part.share_url,
                        direct_url: resolved.url,
                        file_name: resolved.file_name,
                    }),
                    Err(error) => {
                        record_first_error(&first_error, error);
                        stop.store(true, Ordering::Release);
                        break;
                    }
                }
            });
        }
    });

    if let Some(error) = into_recovered(first_error) {
        return Err(error);
    }
    let mut output = into_recovered(output);
    output.sort_by_key(|part| part.index);
    if output.len() != set.manifest.part_count {
        return Err(CoreError::new(
            "fragment_resolve_incomplete",
            "未能解析全部分片",
            true,
        ));
    }
    Ok(json!({
        "mode": set.manifest.mode.as_str(),
        "originalName": set.manifest.original_name,
        "partCount": set.manifest.part_count,
        "parts": output,
    }))
}

pub(crate) fn download_all(
    service: &LibraryService,
    text: &str,
    destination_directory: &str,
    operation: Option<&OperationHandle>,
) -> CoreResult<Value> {
    let set = parse_part_links(text)?;
    let destination_directory =
        super::download::validate_destination_directory(destination_directory)?;
    let destination = destination_directory.join(&set.manifest.original_name);
    if destination.exists() {
        return Err(CoreError::new(
            "already_exists",
            "分片重组目标文件已存在",
            false,
        ));
    }

    let temp_root = create_temp_root()?;
    let result = download_and_reassemble(service, set, &temp_root, &destination, operation);
    let _ = fs::remove_dir_all(&temp_root);
    result
}

fn download_and_reassemble(
    service: &LibraryService,
    set: FragmentLinkSet,
    temp_root: &Path,
    destination: &Path,

    operation: Option<&OperationHandle>,
) -> CoreResult<Value> {
    if let Some(operation) = operation {
        operation.check_cancelled()?;
        operation.set_total_units(set.manifest.part_count);
        operation.set_transfer_progress(0, 0);
    }

    let mut jobs = VecDeque::with_capacity(set.parts.len());
    for part in set.parts.iter().cloned() {
        let part_directory = temp_root.join(format!(
            "{:0width$}",
            part.index,
            width = set.manifest.binary_width
        ));
        fs::create_dir_all(&part_directory).map_err(CoreError::io)?;
        jobs.push_back((part, part_directory));
    }

    let queue = Mutex::new(jobs);
    let output = Mutex::new(Vec::<DownloadedPart>::with_capacity(set.parts.len()));
    let first_error = Mutex::new(None::<CoreError>);
    let stop = AtomicBool::new(false);
    let workers = crate::parallelism::network_workers(set.parts.len());

    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                if let Some(operation) = operation {
                    if let Err(error) = operation.check_cancelled() {
                        record_first_error(&first_error, error);
                        stop.store(true, Ordering::Release);
                        break;
                    }
                }
                let job = {
                    let mut queue = recover_lock(&queue);
                    queue.pop_front()
                };
                let Some((part, part_directory)) = job else {
                    break;
                };
                let directory = part_directory.to_string_lossy().into_owned();
                match service.download(
                    format!("fragment:{}", part.index),
                    part.share_url,
                    String::new(),
                    directory,
                    None,
                ) {
                    Ok(downloaded) => {
                        if let Some(operation) = operation {
                            operation.add_transferred_bytes(
                                usize::try_from(downloaded.bytes_written).unwrap_or(usize::MAX),
                            );
                            operation.complete_unit(0);
                        }
                        recover_lock(&output).push(DownloadedPart {
                            index: part.index,
                            path: PathBuf::from(downloaded.path),
                            bytes: downloaded.bytes_written,
                        });
                    }
                    Err(error) => {
                        record_first_error(&first_error, error);
                        stop.store(true, Ordering::Release);
                        break;
                    }
                }
            });
        }
    });

    if let Some(error) = into_recovered(first_error) {
        return Err(error);
    }
    let mut downloaded = into_recovered(output);
    downloaded.sort_by_key(|part| part.index);
    if downloaded.len() != set.manifest.part_count {
        return Err(CoreError::new(
            "fragment_download_incomplete",
            "未能下载全部分片",
            true,
        ));
    }
    if let Some(operation) = operation {
        operation.check_cancelled()?;
    }

    let paths = downloaded
        .iter()
        .map(|part| part.path.clone())
        .collect::<Vec<_>>();
    let bytes_written = reassemble_parts(&set.manifest, &paths, destination)?;
    let downloaded_bytes = downloaded
        .iter()
        .fold(0u64, |total, part| total.saturating_add(part.bytes));

    Ok(json!({
        "path": destination.to_string_lossy(),
        "fileName": set.manifest.original_name,
        "mode": set.manifest.mode.as_str(),
        "partCount": set.manifest.part_count,
        "downloadedBytes": downloaded_bytes,
        "bytesWritten": bytes_written,
    }))
}

fn record_first_error(slot: &Mutex<Option<CoreError>>, error: CoreError) {
    let mut slot = recover_lock(slot);
    if slot.is_none() {
        *slot = Some(error);
    }
}

fn recover_lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(value) => value,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn into_recovered<T>(mutex: Mutex<T>) -> T {
    match mutex.into_inner() {
        Ok(value) => value,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_accepts_canonical_part_set() {
        let manifest = crate::fragment::FragmentManifest::new(
            crate::fragment::FragmentMode::ByteSplit,
            "demo.apk".to_owned(),
            64,
            2,
            false,
        )
        .unwrap();
        let text = [
            manifest.part_uri(1, "https://www.lanzoux.com/a").unwrap(),
            manifest.part_uri(2, "https://www.lanzoux.com/b").unwrap(),
        ]
        .join("\n");
        let value = inspect(&text).unwrap();
        assert_eq!(value["originalName"], "demo.apk");
        assert_eq!(value["partCount"], 2);
    }
}
