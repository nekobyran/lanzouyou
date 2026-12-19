//! Explicit user-selected export in the existing strict v2 rule format.
use super::{
    source_registry::{self, RepositoryExportMode},
    workspace,
};
use crate::error::{CoreError, CoreResult};
use serde_json::{json, Value};
use std::path::Path;

pub(crate) fn export(
    root: &str,
    destination: &str,
    workspace_ids: &[String],
    catalog_ids: &[String],
    mode: Option<RepositoryExportMode>,
) -> CoreResult<Value> {
    if workspace_ids.is_empty() && catalog_ids.is_empty() {
        return Err(CoreError::invalid("请选择来源"));
    }
    let mut sources = workspace::selected_rule_sources(root, workspace_ids)?;
    if !catalog_ids.is_empty() {
        sources.extend(source_registry::with_registry(root, |registry| {
            registry.selected_rule_sources(catalog_ids, mode)
        })?);
    }
    let (count, bytes) = source_registry::serialize_selected_rules(sources)?;
    let destination =
        source_registry::validate_absolute_path(Path::new(destination), "destinationPath")?;
    source_registry::atomic_write(&destination, &bytes, false)?;
    Ok(json!({"count":count,"bytesWritten":bytes.len()}))
}
