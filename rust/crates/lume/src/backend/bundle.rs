use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use crate::{
    backend::descriptors::BackendDescriptors,
    core,
    interpreter::merged_runtime_program,
    ir,
    lower::lower_program,
    resolver::{LocatedDiagnostic, ModuleGraph, ModuleLoadOptions, load_module_graph_with_options},
    typecheck::check_graph,
};

/// Checked, merged, and lowered program state shared by non-interpreter backends.
#[derive(Debug, Clone)]
pub struct BackendBundle {
    pub root_path: PathBuf,
    pub root_display_path: String,
    pub core_bodies: HashMap<ir::FunctionId, core::CallableBody>,
    pub ir: ir::Program,
    pub descriptors: BackendDescriptors,
    pub function_source_paths: HashMap<ir::FunctionId, String>,
}

#[derive(Debug, Clone, Default)]
pub struct BackendBundleResult {
    pub diagnostics: Vec<LocatedDiagnostic>,
    pub warnings: Vec<LocatedDiagnostic>,
    pub bundle: Option<BackendBundle>,
}

pub fn build_backend_bundle(path: impl AsRef<Path>) -> Result<BackendBundleResult, String> {
    build_backend_bundle_with_load_options(path, &ModuleLoadOptions::default())
}

pub(crate) fn build_backend_bundle_with_load_options(
    path: impl AsRef<Path>,
    load_options: &ModuleLoadOptions,
) -> Result<BackendBundleResult, String> {
    let (graph, root_path) = load_module_graph_with_options(path, load_options)?;
    build_backend_bundle_from_graph(graph, root_path)
}

pub(crate) fn build_backend_bundle_from_graph(
    graph: ModuleGraph,
    root_path: PathBuf,
) -> Result<BackendBundleResult, String> {
    let checked = check_graph(graph.clone(), root_path.clone())?;
    if !checked.result.diagnostics.is_empty() {
        return Ok(BackendBundleResult {
            diagnostics: checked.result.diagnostics,
            warnings: checked.result.warnings,
            bundle: None,
        });
    }
    let warnings = checked.result.warnings;

    let root_module = graph
        .modules
        .get(&root_path)
        .ok_or_else(|| format!("loaded root module missing {}", root_path.display()))?;
    let root_display_path = root_module.display_path.clone();
    let ast = merged_runtime_program(&graph, &root_path, &checked.checked_types)?;

    let lowered = lower_program(&ast);
    if !lowered.diagnostics.is_empty() {
        return Ok(BackendBundleResult {
            diagnostics: lowered
                .diagnostics
                .into_iter()
                .map(|diagnostic| LocatedDiagnostic {
                    path: root_display_path.clone(),
                    diagnostic,
                })
                .collect(),
            warnings,
            bundle: None,
        });
    }

    let core_bodies = lowered.core_bodies;
    let ir = lowered
        .program
        .expect("ir program after successful lowering");
    let descriptors = BackendDescriptors::from_ir(&ir);
    let function_source_paths = crate::interpreter::function_source_paths(&graph, &root_path, &ir);

    Ok(BackendBundleResult {
        diagnostics: Vec::new(),
        warnings,
        bundle: Some(BackendBundle {
            root_path,
            root_display_path,
            core_bodies,
            ir,
            descriptors,
            function_source_paths,
        }),
    })
}
