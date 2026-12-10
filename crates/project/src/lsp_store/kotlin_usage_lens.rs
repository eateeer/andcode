//! Kotlin exposes semantic references and declaration ranges separately from its run/debug lenses.

use std::{path::Path, time::Duration};

use anyhow::{Context as _, Result, ensure};
use collections::HashSet;
use lsp::{CodeLens, LanguageServer, SymbolKind};
use serde_json::{Value, json};

use super::LanguageServerProgress;
use crate::lsp_command::file_path_to_lsp_url;

/// Client-side command for navigating the same locations that supplied a Kotlin count.
pub const SHOW_USAGES: &str = "andcode.showKotlinUsages";

/// The bundled server reports both Gradle import and index construction through work progress.
pub(crate) fn is_index_work(work: &LanguageServerProgress) -> bool {
    matches!(
        work.title.as_deref(),
        Some("Importing" | "Restoring Kotlin workspace" | "Indexing")
    )
}

/// Query the import outcome as the server can finish before the editor opens the file.
#[derive(Debug)]
pub(crate) enum WorkspaceImportState {}

impl lsp::request::Request for WorkspaceImportState {
    type Params = Value;
    type Result = Value;
    const METHOD: &'static str = "intellij/workspaceImportState";
}

/// Ask for declaration names once per document; the existing lens resolver handles visible rows.
pub(crate) async fn append(
    lenses: &mut Vec<CodeLens>,
    server: &LanguageServer,
    path: &Path,
    timeout: Duration,
) -> Result<()> {
    let state = server
        .request::<WorkspaceImportState>(json!({}), timeout)
        .await
        .into_response()?;
    if state["phase"] != "FINISHED"
        || !state["folders"].as_array().is_some_and(|folders| {
            !folders.is_empty() && folders.iter().all(|folder| folder["status"] == "SUCCESS")
        })
    {
        return Ok(());
    }
    let uri = file_path_to_lsp_url(path)?;
    let symbols = server
        .request::<lsp::request::DocumentSymbolRequest>(
            lsp::DocumentSymbolParams {
                text_document: lsp::TextDocumentIdentifier { uri: uri.clone() },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
            timeout,
        )
        .await
        .into_response()?;
    let Some(lsp::DocumentSymbolResponse::Nested(symbols)) = symbols else {
        return Ok(());
    };
    let mut pending = symbols;
    while let Some(symbol) = pending.pop() {
        match symbol.kind {
            // Kotlin reports primary-constructor val/var properties as class-level variables.
            SymbolKind::METHOD
            | SymbolKind::FUNCTION
            | SymbolKind::FIELD
            | SymbolKind::PROPERTY
            | SymbolKind::VARIABLE
            | SymbolKind::CONSTANT => {
                lenses.push(CodeLens {
                    range: symbol.selection_range,
                    command: None,
                    data: Some(json!({"andcodeKotlinUsageUri": uri})),
                });
            }
            SymbolKind::CLASS
            | SymbolKind::OBJECT
            | SymbolKind::INTERFACE
            | SymbolKind::ENUM
            | SymbolKind::STRUCT
            | SymbolKind::NAMESPACE
            | SymbolKind::FILE
            | SymbolKind::PACKAGE => {
                pending.extend(symbol.children.into_iter().flatten());
            }
            _ => {}
        }
    }
    Ok(())
}

/// The marker travels with an unresolved lens when a remote editor requests its count.
pub(super) fn is_usage_lens(lens: &CodeLens) -> bool {
    lens.data
        .as_ref()
        .and_then(|data| data.get("andcodeKotlinUsageUri"))
        .is_some_and(Value::is_string)
}

/// Count distinct reference locations directly, without opening every caller's buffer.
pub(super) async fn resolve(
    server: &LanguageServer,
    lens: &mut CodeLens,
    timeout: Duration,
) -> Result<()> {
    ensure!(
        server.name().0.as_ref() == "kotlin-lsp",
        "Unexpected Kotlin lens provider"
    );
    let uri: lsp::Uri = lens
        .data
        .as_ref()
        .and_then(|data| data["andcodeKotlinUsageUri"].as_str())
        .context("Missing Kotlin declaration URI")?
        .parse()?;
    let position = lens.range.start;
    let locations = server
        .request::<lsp::request::References>(
            lsp::ReferenceParams {
                text_document_position: lsp::TextDocumentPositionParams {
                    text_document: lsp::TextDocumentIdentifier { uri: uri.clone() },
                    position,
                },
                context: lsp::ReferenceContext {
                    include_declaration: false,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
            timeout,
        )
        .await
        .into_response()?
        .context("Kotlin references unavailable")?;
    let mut seen = HashSet::default();
    let locations: Vec<_> = locations
        .into_iter()
        .filter(|location| {
            !(location.uri == uri && location.range == lens.range) && seen.insert(location.clone())
        })
        .collect();
    let title = match locations.len() {
        0 => "no usages".to_owned(),
        1 => "1 usage".to_owned(),
        count => format!("{count} usages"),
    };
    lens.command = Some(lsp::Command {
        title,
        command: SHOW_USAGES.into(),
        arguments: Some(vec![json!(uri), json!(position), json!(locations)]),
    });
    Ok(())
}
