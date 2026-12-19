#[cfg(test)]
use std::cell::Cell;
use std::sync::Mutex;

use once_cell::sync::OnceCell;
use serde_json::{json, Value};

use crate::{
    error::{CoreError, CoreResult, Envelope},
    icon,
    library::{self, LibraryService},
    model::Command,
    operation::{self, OperationHandle, OperationKind},
    session::SessionClient,
    update,
};

static SESSION: OnceCell<Mutex<SessionClient>> = OnceCell::new();
static LIBRARY: OnceCell<LibraryService> = OnceCell::new();
static PREMIUM: OnceCell<Mutex<crate::premium::PremiumClient>> = OnceCell::new();

#[cfg(test)]
thread_local! {
    static VALIDATION_ONLY: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn with_validation_only<T>(action: impl FnOnce() -> T) -> T {
    VALIDATION_ONLY.with(|flag| {
        let previous = flag.replace(true);
        let result = action();
        flag.set(previous);
        result
    })
}

#[cfg(test)]
fn validation_only() -> bool {
    VALIDATION_ONLY.with(Cell::get)
}

#[derive(Clone, Copy)]
enum CoreScope {
    Combined,
    Parser,
    Management,
}

pub fn dispatch_json(request: &str) -> String {
    dispatch_json_scoped(request, CoreScope::Combined)
}

pub fn parser_dispatch_json(request: &str) -> String {
    dispatch_json_scoped(request, CoreScope::Parser)
}

pub fn management_dispatch_json(request: &str) -> String {
    dispatch_json_scoped(request, CoreScope::Management)
}

fn dispatch_json_scoped(request: &str, scope: CoreScope) -> String {
    let envelope = match serde_json::from_str::<Command>(request) {
        Ok(command) if command_allowed_in_scope(&command, scope) => {
            #[cfg(test)]
            if validation_only() {
                Envelope::success(json!({"validated": true}))
            } else {
                execute_global(command)
            }
            #[cfg(not(test))]
            {
                execute_global(command)
            }
        }
        Ok(_) => Envelope::failure(CoreError::new(
            "unsupported_core_command",
            "该命令不属于当前独立核心",
            false,
        )),
        Err(_) => Envelope::failure(CoreError::new(
            "invalid_request",
            "请求 JSON 或 op 无效",
            false,
        )),
    };
    serde_json::to_string(&envelope).unwrap_or_else(|_| {
        r#"{"ok":false,"data":null,"error":{"code":"internal_error","message":"响应序列化失败","retriable":false}}"#.to_owned()
    })
}

fn command_allowed_in_scope(command: &Command, scope: CoreScope) -> bool {
    match scope {
        CoreScope::Combined => true,
        CoreScope::Parser => command.is_parser_core(),
        CoreScope::Management => command.is_management_core(),
    }
}

fn execute_global(command: Command) -> Envelope {
    let control = match &command {
        Command::Feedback { command } => Some(crate::feedback::execute(command.clone())),
        Command::GithubAccount { command } => Some(crate::github_account::execute(command.clone())),
        Command::LzpMarket { command } => Some(crate::lzpmarket::execute(command.clone())),
        Command::LzpMarketCatalog { command } => {
            Some(crate::lzpmarket_catalog::execute(command.clone()))
        }
        Command::AppUpdateCheck {
            current_version,
            prefer_mirror,
            channel,
        } => Some(
            update::check_app(current_version, *prefer_mirror, *channel).and_then(|info| {
                serde_json::to_value(info)
                    .map_err(|_| CoreError::new("internal_error", "更新信息序列化失败", false))
            }),
        ),
        Command::RuntimeCapabilities => Some(Ok(json!({
            "logicalCpus": crate::parallelism::device_parallelism(),
            "networkWorkers": crate::parallelism::network_worker_capacity(),
            "transferWorkers": crate::parallelism::transfer_worker_capacity(),
            "asyncWorkers": crate::parallelism::runtime_async_workers(),
            "blockingWorkers": crate::parallelism::runtime_blocking_workers(),
        }))),
        Command::LibraryImportVerificationCookie { url, cookie } => Some(
            library::import_verification_cookie(url, cookie)
                .map(|imported| json!({"imported": imported})),
        ),
        Command::OperationStatus { operation_id } => Some(operation::status(operation_id)),
        Command::OperationPause { operation_id } => Some(
            library::pause_transfer_if_present(operation_id)
                .and_then(|_| operation::pause(operation_id)),
        ),
        Command::OperationResume { operation_id } => Some(
            library::resume_transfer_if_present(operation_id)
                .and_then(|_| operation::resume(operation_id)),
        ),
        Command::OperationCancel {
            operation_id,
            preserve_partial,
        } => Some(
            operation::cancel_with_preserve(operation_id, *preserve_partial).and_then(|status| {
                library::cancel_transfer_if_present(operation_id).map(|_| status)
            }),
        ),
        Command::OperationForget { operation_id } => Some(
            library::forget_transfer_if_present(operation_id)
                .and_then(|_| operation::forget(operation_id)),
        ),
        _ => None,
    };
    if let Some(result) = control {
        return envelope(result);
    }

    let operation = match operation_for_command(&command) {
        Ok(operation) => operation,
        Err(error) => return Envelope::failure(error),
    };
    let result = execute_global_operation(command, operation.as_ref());
    if let Some(operation) = &operation {
        operation.finish_result(&result);
    }
    envelope(result)
}

fn execute_global_operation(
    command: Command,
    operation: Option<&OperationHandle>,
) -> CoreResult<Value> {
    let command = match command {
        Command::LzpMarketProjects { command } => {
            return crate::lzpmarket_projects::execute(
                command,
                &crate::lzpmarket_projects::NativeAssetFetcher,
                operation,
            )
        }
        command => command,
    };
    // Multi-account premium save carries its own explicit account plan and must
    // never enter the process-wide premium session lock.
    if matches!(command, Command::PremiumAccountSave { .. }) {
        if let Command::PremiumAccountSave { plan, .. } = command {
            return crate::premium::save::execute(plan, operation);
        }
    }
    if matches!(command, Command::PremiumAccountLogin { .. }) {
        if let Command::PremiumAccountLogin { account, password } = command {
            return crate::premium::save::login_once(&account, &password);
        }
    }
    if matches!(command, Command::PremiumAccountCheck { .. }) {
        if let Command::PremiumAccountCheck { accounts } = command {
            return crate::premium::save::check_accounts(&accounts);
        }
    }
    if let Command::Cloud { provider, command } = command {
        let command = crate::cloud_driver::ordinary_command(*command)?;
        return match provider {
            crate::cloud_driver::CloudProvider::Ordinary => execute_ordinary(command, operation),
            crate::cloud_driver::CloudProvider::Premium => {
                execute_premium(command, operation, true)
            }
        };
    }
    if command.is_library() {
        return LIBRARY
            .get_or_init(LibraryService::new)
            .execute(command, operation);
    }
    if command.is_premium() {
        return execute_premium(command, operation, false);
    }
    execute_ordinary(command, operation)
}

fn execute_premium(
    command: Command,
    operation: Option<&OperationHandle>,
    unified: bool,
) -> CoreResult<Value> {
    let changes_authorization = matches!(
        &command,
        Command::Login { .. }
            | Command::RestoreSession { .. }
            | Command::Logout
            | Command::PremiumLogin { .. }
            | Command::PremiumRestoreSession { .. }
            | Command::PremiumLogout
    );
    let premium =
        PREMIUM.get_or_try_init(|| crate::premium::PremiumClient::new().map(Mutex::new))?;
    let mut premium = premium
        .lock()
        .map_err(|_| CoreError::new("internal_error", "优享会话状态锁已损坏", false))?;
    let result = if unified {
        crate::cloud_driver::execute_premium(&mut premium, command, operation)
    } else {
        match command {
            Command::PremiumSettings { command } => premium.settings_action(command),
            command => premium.execute(command),
        }
    };
    if let Err(error) = &result {
        if error.code == "session_expired" {
            premium.clear();
            library::set_premium_authorization(premium.public_authorization());
        }
    }
    if changes_authorization {
        library::set_premium_authorization(premium.public_authorization());
    }
    result
}

fn execute_ordinary(command: Command, operation: Option<&OperationHandle>) -> CoreResult<Value> {
    let session = SESSION.get_or_try_init(|| SessionClient::new().map(Mutex::new))?;
    let mut session = session
        .lock()
        .map_err(|_| CoreError::new("internal_error", "会话状态锁已损坏", false))?;
    let result = execute(&mut session, command, operation);
    if let Err(error) = &result {
        if error.code == "session_expired" {
            session.clear();
        }
    }
    result
}

fn operation_for_command(command: &Command) -> CoreResult<Option<OperationHandle>> {
    match command {
        Command::LzpMarketProjects {
            command:
                crate::lzpmarket_projects::LzpMarketProjectsAction::GithubDiscover {
                    operation_id, ..
                },
        } => operation::begin(operation_id.as_deref(), OperationKind::GithubMarketDiscover),
        Command::LzpMarketProjects {
            command:
                crate::lzpmarket_projects::LzpMarketProjectsAction::GithubPublish {
                    operation_id, ..
                },
        } => operation::begin(operation_id.as_deref(), OperationKind::GithubMarketPublish),
        Command::LibraryWorkspaceCall { command, .. } => operation_for_command(command),
        Command::Cloud { command, .. } => operation_for_command(command),
        Command::Upload { operation_id, .. } | Command::UploadFragmented { operation_id, .. } => {
            operation::begin(operation_id.as_deref(), OperationKind::Upload)
        }
        Command::UploadDirectory { operation_id, .. } => {
            operation::begin(operation_id.as_deref(), OperationKind::DirectoryUpload)
        }
        Command::PremiumAccountSave { operation_id, .. } => {
            operation::begin(operation_id.as_deref(), OperationKind::PremiumSave)
        }
        Command::ReplaceFile { operation_id, .. } => {
            operation::begin(operation_id.as_deref(), OperationKind::ReplaceFile)
        }
        Command::Download { operation_id, .. }
        | Command::LibraryDownload { operation_id, .. }
        | Command::FragmentDownload { operation_id, .. } => {
            operation::begin(operation_id.as_deref(), OperationKind::Download)
        }
        Command::LibrarySearch { operation_id, .. } => {
            operation::begin(operation_id.as_deref(), OperationKind::LibrarySearch)
        }
        Command::CatalogSearch { operation_id, .. } => {
            operation::begin(operation_id.as_deref(), OperationKind::LibrarySearch)
        }
        Command::CatalogDownload { operation_id, .. } => {
            operation::begin(operation_id.as_deref(), OperationKind::Download)
        }
        Command::CatalogCollect { operation_id, .. } => {
            operation::begin(operation_id.as_deref(), OperationKind::LibraryCollect)
        }
        _ => Ok(None),
    }
}

fn envelope(result: CoreResult<Value>) -> Envelope {
    match result {
        Ok(data) => Envelope::success(data),
        Err(error) => Envelope::failure(error),
    }
}

pub(crate) fn execute(
    session: &mut SessionClient,
    command: Command,
    operation: Option<&OperationHandle>,
) -> CoreResult<Value> {
    match command {
        Command::Cloud { .. } => Err(CoreError::invalid("云盘驱动命令必须由所选驱动执行")),
        Command::StaticIndexImport { .. }
        | Command::StaticIndexList { .. }
        | Command::StaticIndexSelect { .. }
        | Command::StaticIndexDelete { .. }
        | Command::StaticIndexSetEnabled { .. } => {
            Err(CoreError::invalid("静态索引命令必须由公共软件库执行"))
        }
        Command::Login { account, password } => {
            let result = session.login(&account, &password)?;
            library::set_premium_authorization(library::PremiumAuthorization::default());
            Ok(result)
        }
        Command::RestoreSession { cookie } => {
            let result = session.restore(&cookie)?;
            library::set_premium_authorization(library::PremiumAuthorization::default());
            Ok(result)
        }
        Command::Logout => session.logout(),
        Command::SessionInfo => Ok(session.session_info()),
        Command::List {
            folder_id,
            page,
            page_size,
        } => session.list(&folder_id, page, page_size),
        Command::MoveTargets => session.move_targets(),
        Command::Mkdir {
            parent_id,
            name,
            description,
        } => session.mkdir(&parent_id, &name, &description),
        Command::Rename {
            id,
            is_folder,
            name,
        } => session.rename(&id, is_folder, &name),
        Command::Move {
            id,
            is_folder,
            target_id,
        } => session.move_item(&id, is_folder, &target_id),
        Command::Delete { id, is_folder } => session.delete(&id, is_folder),
        Command::ShareInfo { id, is_folder } => session.share_info(&id, is_folder),
        Command::GetDescription { id, is_folder } => session.get_description(&id, is_folder),
        Command::AccountCapabilities => session.account_capabilities(),
        Command::AccountSettings { command } => session.settings_action(
            serde_json::from_value(command)
                .map_err(|_| CoreError::invalid("普通版设置指令无效"))?,
        ),
        Command::SetPassword {
            id,
            is_folder,
            password,
        } => session.set_password(&id, is_folder, &password),
        Command::SetDescription {
            id,
            is_folder,
            description,
        } => session.set_description(&id, is_folder, &description),
        Command::Upload {
            folder_id,
            path,
            compat_wrap,
            kind,
            operation_id: _,
        } => session.upload_with_operation(&folder_id, &path, compat_wrap, kind, operation),
        Command::UploadFragmented {
            folder_id,
            path,
            checkpoint_directory,
            mode,
            split,
            operation_id: _,
        } => session.upload_fragmented(
            &folder_id,
            &path,
            mode,
            &split,
            operation,
            &checkpoint_directory,
        ),
        Command::FragmentUploadPlan { path, mode, split } => {
            let plan = session.fragment_upload_plan(&path, mode, &split)?;
            serde_json::to_value(plan)
                .map_err(|_| CoreError::new("internal_error", "分片上传计划序列化失败", false))
        }
        Command::ProviderCapabilities => Ok(crate::cloud_driver::provider_capabilities(
            crate::cloud_driver::CloudProvider::Ordinary,
        )),
        Command::UploadDirectory {
            folder_id,
            path,
            compat_wrap,
            kind,
            auto_apk_icons,
            operation_id: _,
        } => session.upload_directory(
            &folder_id,
            &path,
            compat_wrap,
            kind,
            auto_apk_icons,
            operation,
        ),
        Command::PrepareIcon {
            source_path,
            output_path,
        } => icon::prepare_icon(&source_path, output_path.as_deref()),
        Command::SetIcon { file_id, path } => session.set_icon(&file_id, &path),
        Command::ReplaceFile {
            old_file_id,
            folder_id,
            path,
            compat_wrap,
            icon_path,
            operation_id: _,
        } => session.replace_file(
            &old_file_id,
            &folder_id,
            &path,
            compat_wrap,
            icon_path.as_deref(),
            operation,
        ),
        Command::Download {
            id,
            name,
            destination,
            operation_id: _,
        } => match operation {
            Some(operation) => {
                session.download_with_operation(&id, name.as_deref(), &destination, Some(operation))
            }
            None => session.download(&id, name.as_deref(), &destination),
        },
        Command::Copy {
            id,
            is_folder,
            name,
            target_id,
            temp_dir,
        } => session.copy_item(&id, is_folder, &name, &target_id, &temp_dir),
        Command::RecycleList => session.recycle_list(),
        Command::RecycleRestore { id, is_folder } => session.recycle_action(&id, is_folder, false),
        Command::RecyclePurge { id, is_folder } => session.recycle_action(&id, is_folder, true),
        Command::RecycleEmpty => session.recycle_empty(),
        Command::SourceRegistrySnapshot { .. }
        | Command::SourceRegistryPage { .. }
        | Command::SourceRegistryImportPreview { .. }
        | Command::SourceRegistryCommitImportPreview { .. }
        | Command::SourceRegistryBatchImportText { .. }
        | Command::SourceRegistryBatchImport { .. }
        | Command::SourceRegistryRetest { .. }
        | Command::SourceRegistryUpdateSource { .. }
        | Command::SourceRegistryNodeCategoriesSet { .. }
        | Command::SourceRegistryDeleteSources { .. }
        | Command::SourceRegistryCategoryUpsert { .. }
        | Command::SourceRegistryCategoryDelete { .. }
        | Command::SourceRegistryCategorySetMembers { .. }
        | Command::SourceRegistryCompositeUpsert { .. }
        | Command::SourceRegistryCompositeDelete { .. }
        | Command::SourceRegistryRulesImport { .. }
        | Command::SourceRegistryRulesFetchImport { .. }
        | Command::CatalogSourceShare { .. }
        | Command::SourceSelectionExport { .. }
        | Command::SourceRegistryRulesExport { .. }
        | Command::SourceRegistryExportSeed { .. }
        | Command::SourceRegistryRedactSeed { .. }
        | Command::SourceRegistryInitializeSeed { .. }
        | Command::SourceRegistryRestoreBackup { .. }
        | Command::SourceRegistryRestoreOfficial { .. }
        | Command::SourceRegistryReset { .. }
        | Command::LinkTokenize { .. }
        | Command::WebInputResolve { .. }
        | Command::LinkRoute { .. }
        | Command::FragmentInspect { .. }
        | Command::FragmentResolve { .. }
        | Command::FragmentDownload { .. }
        | Command::CatalogSummary { .. }
        | Command::CatalogPage { .. }
        | Command::CatalogBrowse { .. }
        | Command::CatalogMetadata { .. }
        | Command::CatalogSearch { .. }
        | Command::CatalogSearchStart { .. }
        | Command::CatalogSearchRead { .. }
        | Command::CatalogSearchPause { .. }
        | Command::CatalogSearchResume { .. }
        | Command::CatalogSearchCancel { .. }
        | Command::CatalogSearchForget { .. }
        | Command::CatalogBrowseLink { .. }
        | Command::CatalogDescribe { .. }
        | Command::CatalogResolve { .. }
        | Command::CatalogDownload { .. }
        | Command::CatalogCollect { .. }
        | Command::CatalogCollection { .. }
        | Command::LibraryProbe { .. }
        | Command::LibraryVerifyConnection { .. }
        | Command::LibraryWorkspace { .. }
        | Command::LibraryWorkspaceCall { .. }
        | Command::IndexConfigure { .. }
        | Command::IndexStatus { .. }
        | Command::IndexStart { .. }
        | Command::LibraryBrowse { .. }
        | Command::LibraryMetadata { .. }
        | Command::LibrarySearch { .. }
        | Command::LibrarySearchStart { .. }
        | Command::LibrarySearchRead { .. }
        | Command::LibrarySearchPause { .. }
        | Command::LibrarySearchResume { .. }
        | Command::LibrarySearchCancel { .. }
        | Command::LibrarySearchForget { .. }
        | Command::LibraryCollect { .. }
        | Command::LibraryResolve { .. }
        | Command::LibraryDownload { .. }
        | Command::LibraryDescribe { .. }
        | Command::LibraryReadDocument { .. }
        | Command::LibraryFetchAsset { .. }
        | Command::LibraryRepackageAndroid { .. }
        | Command::LibraryRepackageWindows { .. } => {
            return Err(CoreError::invalid("公共软件库命令必须由独立会话执行"))
        }
        Command::PremiumLogin { .. }
        | Command::PremiumRestoreSession { .. }
        | Command::PremiumSessionInfo
        | Command::PremiumLogout
        | Command::PremiumList { .. }
        | Command::PremiumMkdir { .. }
        | Command::PremiumRename { .. }
        | Command::PremiumMove { .. }
        | Command::PremiumCopy { .. }
        | Command::PremiumDelete { .. }
        | Command::PremiumRecycleList { .. }
        | Command::PremiumRecycleRestore { .. }
        | Command::PremiumRecyclePurge { .. }
        | Command::PremiumRecycleEmpty
        | Command::PremiumShareInfo { .. }
        | Command::PremiumSetPassword { .. }
        | Command::PremiumSetDescription { .. }
        | Command::PremiumDownload { .. }
        | Command::PremiumUpload { .. }
        | Command::PremiumTransfer { .. }
        | Command::PremiumAccountSettings
        | Command::PremiumAccountSave { .. }
        | Command::PremiumAccountLogin { .. }
        | Command::PremiumAccountCheck { .. }
        | Command::PremiumSettings { .. } => {
            return Err(CoreError::invalid("优享版命令必须由独立会话执行"))
        }
        Command::Feedback { .. }
        | Command::GithubAccount { .. }
        | Command::LzpMarket { .. }
        | Command::LzpMarketProjects { .. }
        | Command::LzpMarketCatalog { .. }
        | Command::AppUpdateCheck { .. }
        | Command::RuntimeCapabilities
        | Command::LibraryImportVerificationCookie { .. }
        | Command::OperationStatus { .. }
        | Command::OperationPause { .. }
        | Command::OperationResume { .. }
        | Command::OperationCancel { .. }
        | Command::OperationForget { .. } => {
            return Err(CoreError::invalid("操作控制命令必须在会话锁外执行"))
        }
    }
    .map(|value| if value.is_null() { json!({}) } else { value })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_driver_session_info_uses_the_selected_provider() {
        for provider in ["ordinary", "premium"] {
            let request = json!({"op":"cloud","provider":provider,"command":{"op":"session_info"}})
                .to_string();
            let response: Value =
                serde_json::from_str(&management_dispatch_json(&request)).unwrap();
            assert_eq!(response["ok"], true, "{provider}: {response}");
            assert!(response["data"]["authenticated"].is_boolean());
            assert!(response["data"].get("cookie").is_none());
            assert!(response["data"].get("token").is_none());
            let parser: Value = serde_json::from_str(&parser_dispatch_json(&request)).unwrap();
            assert_eq!(parser["error"]["code"], "unsupported_core_command");
        }
    }

    #[test]
    fn cloud_driver_rejects_non_cloud_operations_before_session_execution() {
        let response: Value = serde_json::from_str(&management_dispatch_json(
            r#"{"op":"cloud","provider":"ordinary","command":{"op":"runtime_capabilities"}}"#,
        ))
        .unwrap();
        assert_eq!(response["error"]["code"], "invalid_argument");
    }

    #[test]
    fn test_execute_session_info_has_no_cookie() {
        let mut session = SessionClient::for_test("http://127.0.0.1:9".to_owned()).unwrap();
        session.cookie = "secret=value".to_owned();
        session.uid = "123".to_owned();
        let value = execute(&mut session, Command::SessionInfo, None).unwrap();
        assert_eq!(value["authenticated"], true);
        assert!(value.get("cookie").is_none());
    }

    #[test]
    fn test_library_verify_connection_rejects_unknown_preset_and_unsafe_origin() {
        for request in [
            r#"{"op":"library_verify_connection","origin":"https://www.lanzoux.com","uaPreset":"mobileSafari"}"#,
            r#"{"op":"library_verify_connection","origin":"http://www.lanzoux.com","uaPreset":"mobileChrome"}"#,
            r#"{"op":"library_verify_connection","origin":"https://www.lanzoux.com/b123","uaPreset":"mobileChrome"}"#,
            r#"{"op":"library_verify_connection","origin":"https://example.com","uaPreset":"mobileChrome"}"#,
        ] {
            let response: Value = serde_json::from_str(&dispatch_json(request)).unwrap();
            assert_eq!(response["ok"], false, "{request}");
            assert_eq!(response["error"]["code"], "invalid_argument", "{request}");
            assert_eq!(response["error"]["retriable"], false, "{request}");
        }
    }

    #[test]
    fn test_operation_controls_are_available_without_session_lock() {
        let operation = operation::begin(Some("dispatch-control-test"), OperationKind::Download)
            .unwrap()
            .unwrap();
        let session = SESSION
            .get_or_try_init(|| SessionClient::new().map(Mutex::new))
            .unwrap();
        let session_guard = session.lock().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let status =
                dispatch_json(r#"{"op":"operation_status","operationId":"dispatch-control-test"}"#);
            let cancelled =
                dispatch_json(r#"{"op":"operation_cancel","operationId":"dispatch-control-test"}"#);
            sender.send((status, cancelled)).unwrap();
        });

        let (status, cancelled) = receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("control operations must not wait for the session mutex");
        let status: Value = serde_json::from_str(&status).unwrap();
        assert_eq!(status["ok"], true);
        assert_eq!(status["data"]["state"], "running");

        let cancelled: Value = serde_json::from_str(&cancelled).unwrap();
        assert_eq!(cancelled["data"]["state"], "cancelling");
        assert_eq!(operation.check_cancelled().unwrap_err().code, "cancelled");
        operation.finish_cancelled();
        drop(session_guard);
        worker.join().unwrap();

        let forgotten: Value = serde_json::from_str(&dispatch_json(
            r#"{"op":"operation_forget","operationId":"dispatch-control-test"}"#,
        ))
        .unwrap();
        assert_eq!(forgotten["data"]["forgotten"], true);
    }

    #[test]
    fn test_library_download_uses_real_download_operation_kind() {
        let command = serde_json::from_str::<Command>(
            r#"{"op":"library_download","sourceId":"source-one","shareUrl":"https://www.lanzouw.com/file","destinationDirectory":"downloads","operationId":"library-download-routing-test"}"#,
        )
        .unwrap();

        let operation = operation_for_command(&command).unwrap().unwrap();
        let status = operation::status("library-download-routing-test").unwrap();

        assert_eq!(status["kind"], "download");
        operation.finish_success();
        operation::forget("library-download-routing-test").unwrap();
    }

    #[test]
    fn test_library_download_dispatch_finishes_failed_operation_without_echoing_secrets() {
        let response = dispatch_json(
            r#"{"op":"library_download","sourceId":"source-one","shareUrl":"https://www.lanzouw.com/file","password":"never-echo-this","destinationDirectory":"relative","operationId":"library-download-failure-test"}"#,
        );
        let value: Value = serde_json::from_str(&response).unwrap();

        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "invalid_argument");
        assert!(!response.contains("never-echo-this"));
        assert!(!response.contains("https://www.lanzouw.com/file"));
        let status = operation::status("library-download-failure-test").unwrap();
        assert_eq!(status["kind"], "download");
        assert_eq!(status["state"], "failed");
        operation::forget("library-download-failure-test").unwrap();
    }

    #[test]
    fn test_catalog_summary_and_page_dispatch_are_bounded_and_password_free() {
        let root = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        let storage_root = root.path().display().to_string();
        let summary_raw = dispatch_json(
            &serde_json::json!({
                "op": "catalog_summary",
                "storageRoot": storage_root,
            })
            .to_string(),
        );
        let summary: Value = serde_json::from_str(&summary_raw).unwrap();
        assert_eq!(summary["ok"], true);
        assert_eq!(summary["data"]["officialCount"], 2_475);
        assert_eq!(summary["data"]["compositeCount"], 10);
        assert_eq!(summary["data"]["nodeCount"], 5_253);

        let page_raw = dispatch_json(
            &serde_json::json!({
                "op": "catalog_page",
                "storageRoot": storage_root,
                "limit": 200,
            })
            .to_string(),
        );
        let page: Value = serde_json::from_str(&page_raw).unwrap();
        assert_eq!(page["ok"], true);
        assert_eq!(page["data"]["total"], 2_485);
        assert_eq!(page["data"]["nodes"].as_array().unwrap().len(), 200);
        assert_eq!(page["data"]["hasMore"], true);

        let combined = format!("{summary_raw}{page_raw}").to_ascii_lowercase();
        for forbidden in ["password", "accesscode", "cookie", "secret"] {
            assert!(!combined.contains(forbidden), "leaked key: {forbidden}");
        }
    }

    #[test]
    fn test_source_registry_dispatch_preview_commit_and_filtered_page_are_password_free() {
        let root = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        let storage_root = root.path().display().to_string();
        let snapshot_raw = dispatch_json(
            &serde_json::json!({
                "op": "source_registry_snapshot",
                "storageRoot": storage_root,
            })
            .to_string(),
        );
        let snapshot: Value = serde_json::from_str(&snapshot_raw).unwrap();
        assert_eq!(snapshot["ok"], true);
        assert_eq!(snapshot["data"]["baselineCount"], 2_485);

        let preview_raw = dispatch_json(
            &serde_json::json!({
                "op": "source_registry_import_preview",
                "storageRoot": storage_root,
                "expectedGeneration": 0,
                "rawText": "https://www.lanzouw.com/dispatch-source private-code",
                "categoryId": "",
            })
            .to_string(),
        );
        let preview: Value = serde_json::from_str(&preview_raw).unwrap();
        assert_eq!(preview["ok"], true);
        assert_eq!(preview["data"]["valid"].as_array().unwrap().len(), 1);
        assert!(!preview_raw.contains("private-code"));
        let preview_id = preview["data"]["previewId"].as_str().unwrap();

        let commit_raw = dispatch_json(
            &serde_json::json!({
                "op": "source_registry_commit_import_preview",
                "storageRoot": storage_root,
                "expectedGeneration": 0,
                "previewId": preview_id,
            })
            .to_string(),
        );
        let commit: Value = serde_json::from_str(&commit_raw).unwrap();
        assert_eq!(commit["ok"], true);
        assert_eq!(commit["data"]["generation"], 1);

        let page_raw = dispatch_json(
            &serde_json::json!({
                "op": "source_registry_page",
                "storageRoot": storage_root,
                "query": "dispatch-source",
                "categoryId": "all",
                "kind": "official",
                "searchable": true,
                "builtIn": false,
                "limit": 100,
            })
            .to_string(),
        );
        let page: Value = serde_json::from_str(&page_raw).unwrap();
        assert_eq!(page["ok"], true);
        assert_eq!(page["data"]["total"], 1);
        let combined =
            format!("{snapshot_raw}{preview_raw}{commit_raw}{page_raw}").to_ascii_lowercase();
        for forbidden in ["password", "accesscode", "cookie", "private-code"] {
            assert!(
                !combined.contains(forbidden),
                "leaked key/value: {forbidden}"
            );
        }
    }

    #[test]
    fn test_library_import_verification_cookie_command_is_global_and_sanitized() {
        let value = dispatch_json(
            r#"{"op":"library_import_verification_cookie","url":"https://wwc.lanzouw.com/s/demo","cookie":"x5sec=ok; acw_tc=kept"}"#,
        );
        assert!(value.contains("\"ok\":true"));
        assert!(value.contains("\"imported\":"));
        assert!(!value.contains("x5sec=ok"));
    }

    #[test]
    fn test_catalog_operations_use_shared_search_download_registry_kinds() {
        let search = serde_json::from_str::<Command>(
            r#"{"op":"catalog_search","storageRoot":"D:\\data","query":"tool","operationId":"catalog-search-kind"}"#,
        )
        .unwrap();
        let search_operation = operation_for_command(&search).unwrap().unwrap();
        assert_eq!(
            operation::status("catalog-search-kind").unwrap()["kind"],
            "library_search"
        );
        search_operation.finish_success();
        operation::forget("catalog-search-kind").unwrap();

        let download = serde_json::from_str::<Command>(
            r#"{"op":"catalog_download","storageRoot":"D:\\data","nodeId":"opaque","destinationDirectory":"downloads","operationId":"catalog-download-kind"}"#,
        )
        .unwrap();
        let download_operation = operation_for_command(&download).unwrap().unwrap();
        assert_eq!(
            operation::status("catalog-download-kind").unwrap()["kind"],
            "download"
        );
        download_operation.finish_success();
        operation::forget("catalog-download-kind").unwrap();
    }

    #[test]
    fn test_workspace_scoped_download_registers_progress_and_cancellation() {
        let command = serde_json::from_value::<Command>(serde_json::json!({
            "op": "library_workspace_call",
            "storageRoot": "D:\\data",
            "command": {
                "op": "library_download",
                "sourceId": "private-source",
                "shareUrl": "https://www.lanzouw.com/iworkspace",
                "destinationDirectory": "downloads",
                "operationId": "workspace-download-cancellation"
            }
        }))
        .unwrap();
        let handle = operation_for_command(&command).unwrap().unwrap();
        let progress = operation::status("workspace-download-cancellation").unwrap();
        assert_eq!(progress["kind"], "download");
        assert_eq!(progress["state"], "running");
        operation::cancel_with_preserve("workspace-download-cancellation", false).unwrap();
        assert!(handle.check_cancelled().is_err());
        handle.finish_success();
        operation::forget("workspace-download-cancellation").unwrap();
    }

    #[test]
    fn test_independent_core_dispatchers_reject_cross_core_commands() {
        let parser_login: Value = serde_json::from_str(&parser_dispatch_json(
            r#"{"op":"login","account":"a","password":"b"}"#,
        ))
        .unwrap();
        assert_eq!(parser_login["ok"], false);
        assert_eq!(parser_login["error"]["code"], "unsupported_core_command");

        let management_fragment: Value = serde_json::from_str(&management_dispatch_json(
            r#"{"op":"fragment_inspect","text":"part:https://www.lanzoux.com/a\npart:https://www.lanzoux.com/b"}"#,
        ))
        .unwrap();
        assert_eq!(management_fragment["ok"], false);
        assert_eq!(
            management_fragment["error"]["code"],
            "unsupported_core_command"
        );

        let parser_fragment: Value = serde_json::from_str(&parser_dispatch_json(
            r#"{"op":"fragment_inspect","text":"part:https://www.lanzoux.com/a\npart:https://www.lanzoux.com/b"}"#,
        ))
        .unwrap();
        assert_eq!(parser_fragment["ok"], true);
        assert_eq!(parser_fragment["data"]["partCount"], 2);

        let management_runtime: Value = serde_json::from_str(&management_dispatch_json(
            r#"{"op":"runtime_capabilities"}"#,
        ))
        .unwrap();
        assert_eq!(management_runtime["ok"], true);
    }

    #[test]
    fn test_catalog_item_reference_rejects_credential_fields_without_echoing_them() {
        let response = dispatch_json(
            r#"{"op":"catalog_describe","itemRef":{"sourceId":"source","title":"tool","url":"https://www.lanzouw.com/tool","shareUrl":"https://www.lanzouw.com/tool","folderId":"","isFolder":false,"password":"never-echo-this"}}"#,
        );
        let value: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "invalid_request");
        assert!(!response.contains("never-echo-this"));
    }
}
