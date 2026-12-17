use std::{fmt::Write as _, io::Write};

use anyhow::Result;
use turbopack_core::code_builder::CodeBuilder;

use crate::{
    chunk::CodeModuleIdAndPath,
    runtime_functions::{TURBOPACK_EXPORT_VALUE, TURBOPACK_LOAD, TURBOPACK_MODULE},
    utils::{StringifyJs, StringifyModuleId},
};

// The chunk scaffolding is written in minified form in every mode, so a chunk whose factories
// are minified individually needs no further minification pass.
const MIXED_ARROW_PREFIX: &str = "(()=>{\"use strict\";return[";
const MIXED_FUNCTION_PREFIX: &str = "(function(){\"use strict\";return[";
const MIXED_SUFFIX: &str = "]})()";
const ALL_STRICT_ARROW_PREFIX: &str = "(()=>{\"use strict\";";
const ALL_STRICT_FUNCTION_PREFIX: &str = "(function(){\"use strict\";";
const ALL_STRICT_SUFFIX: &str = "})()";

/// Minimum number of strict factories that makes hoisting the directive worth its wrapper.
/// Derived from the wrapper sizes and pinned by `strict_thresholds_match_wrapper_sizes`. The
/// mixed wrappers differ in length but land on the same minimum; the all-strict ones do not,
/// which is why arrow support still selects between two constants here.
const MIXED_STRICT_THRESHOLD: usize = 3;
const ALL_STRICT_ARROW_THRESHOLD: usize = 2;
const ALL_STRICT_FUNCTION_THRESHOLD: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StrictFactoryMode {
    /// Every factory is written as is, each strict one carrying its own directive.
    Flat,
    /// The strict factories are grouped into a strict IIFE returning them, followed by the
    /// non-strict factories.
    Mixed,
    /// Every factory is strict, and the whole chunk is wrapped in a strict function.
    AllStrict,
}

/// Selects the smallest representation for this chunk's mix of module factories.
///
/// The chunk items must be sorted with all strict items first, see
/// [`EcmascriptChunkContent::chunk_item_code_module_ids_and_paths`](crate::chunk::EcmascriptChunkContent::chunk_item_code_module_ids_and_paths).
pub fn strict_factory_mode(
    chunk_items: &[CodeModuleIdAndPath],
    supports_arrow_functions: bool,
) -> StrictFactoryMode {
    let strict = chunk_items.iter().filter(|item| item.strict).count();
    let non_strict = chunk_items.len() - strict;
    if strict == 0 {
        return StrictFactoryMode::Flat;
    }

    let mode = if non_strict == 0 {
        StrictFactoryMode::AllStrict
    } else {
        StrictFactoryMode::Mixed
    };
    let threshold = match (mode, supports_arrow_functions) {
        (StrictFactoryMode::Mixed, _) => MIXED_STRICT_THRESHOLD,
        (StrictFactoryMode::AllStrict, true) => ALL_STRICT_ARROW_THRESHOLD,
        (StrictFactoryMode::AllStrict, false) => ALL_STRICT_FUNCTION_THRESHOLD,
        (StrictFactoryMode::Flat, _) => unreachable!(),
    };
    if strict >= threshold {
        mode
    } else {
        StrictFactoryMode::Flat
    }
}

/// Code written around the whole chunk in the all-strict case.
pub fn strict_chunk_wrapper(
    mode: StrictFactoryMode,
    supports_arrow_functions: bool,
) -> Option<(&'static str, &'static str)> {
    (mode == StrictFactoryMode::AllStrict).then_some((
        if supports_arrow_functions {
            ALL_STRICT_ARROW_PREFIX
        } else {
            ALL_STRICT_FUNCTION_PREFIX
        },
        ALL_STRICT_SUFFIX,
    ))
}

const fn mixed_prefix(supports_arrow_functions: bool) -> &'static str {
    if supports_arrow_functions {
        MIXED_ARROW_PREFIX
    } else {
        MIXED_FUNCTION_PREFIX
    }
}

/// Writes the module factories as comma separated array elements (`id,factory,id,factory`),
/// without a leading or trailing comma. In mixed mode the strict factories come first, wrapped in
/// a strict IIFE returning them.
///
/// Every strict factory carries its own `"use strict"` directive. Where the layout places it in
/// a strict context anyway (inside the mixed IIFE, or in an all-strict chunk), the directive is
/// left out (see [`CodeBuilder::push_code_without_strict_directive`]).
///
/// The chunk items must be sorted with all strict items first.
pub fn write_module_factories(
    code: &mut CodeBuilder,
    chunk_items: &[CodeModuleIdAndPath],
    mode: StrictFactoryMode,
    supports_arrow_functions: bool,
) -> Result<()> {
    debug_assert!(
        chunk_items.is_sorted_by_key(|item| !item.strict),
        "strict chunk items must come first"
    );
    let mut in_strict_group = false;
    let mut i = 0;
    let mut next_run = 0;
    while i < chunk_items.len() {
        let item = &chunk_items[i];
        if mode == StrictFactoryMode::Mixed && item.strict != in_strict_group {
            if in_strict_group {
                *code += MIXED_SUFFIX;
                *code += ",";
            } else {
                *code += mixed_prefix(supports_arrow_functions);
            }
            in_strict_group = item.strict;
        } else if i > 0 {
            *code += ",";
        }
        // Preserve registration order and source maps for ordinary factories.
        // Complex chunk descriptors split runs and retain their original code.
        if i >= next_run && item.loader.is_some() && supports_arrow_functions {
            next_run = i + chunk_items[i..]
                .iter()
                .take_while(|item| item.loader.is_some() && !item.strict)
                .count();
            if write_shared_loaders(code, &chunk_items[i..next_run])? {
                i = next_run;
                continue;
            }
        }
        i += 1;
        write!(code, "{},", StringifyJs(&item.id))?;
        if item.strict && mode != StrictFactoryMode::Flat {
            code.push_code_without_strict_directive(&item.code)?;
        } else {
            code.push_code(&item.code)?;
        }
    }
    if in_strict_group {
        *code += MIXED_SUFFIX;
    }
    Ok(())
}

// Keep the table local to a single registration. Hot updates can replace
// each factory independently without looking up an old table or fetching a manifest.
fn write_shared_loaders(code: &mut CodeBuilder, items: &[CodeModuleIdAndPath]) -> Result<bool> {
    if items.len() < 2 {
        return Ok(false);
    }
    let mut table = Vec::new();
    let mut ids = rustc_hash::FxHashMap::default();
    let mut factories = String::new();
    let mut original_size = 0;
    let mut total_paths = 0;
    for item in items {
        let Some(loader) = &item.loader else {
            return Ok(false);
        };
        total_paths += loader.paths.len();
        let indices: Vec<_> = loader
            .paths
            .iter()
            .map(|path| {
                *ids.entry(path).or_insert_with(|| {
                    table.push(path);
                    table.len() - 1
                })
            })
            .collect();
        if !factories.is_empty() {
            factories.push(',');
        }
        let id = StringifyJs(&item.id).to_string();
        original_size += id.len() + item.code.source_code().len();
        write!(
            factories,
            "{id},(__turbopack_context__)=>{{{TURBOPACK_MODULE}.hot.accept();\
             {TURBOPACK_EXPORT_VALUE}(parentImport=>Promise.all({}.\
             map(i=>{TURBOPACK_LOAD}(paths[i]))).then(()=>parentImport({})))}}",
            StringifyJs(&indices),
            StringifyModuleId(&loader.target)
        )?;
    }
    // Avoid adding a wrapper and an indirection for small or disjoint lists.
    if total_paths - table.len() < 16 {
        return Ok(false);
    }
    let pooled = format!("...((paths)=>[{factories}])({})", StringifyJs(&table));
    if pooled.len() >= original_size {
        return Ok(false);
    }
    code.write_all(pooled.as_bytes())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use turbo_tasks::ReadRef;
    use turbopack_core::{
        chunk::ModuleId, code_builder::STRICT_DIRECTIVE, source_map::SourceMapGenerationOptions,
    };

    use super::*;

    /// `threshold` must be the smallest factory count worth grouping: one below it the directives
    /// do not outweigh the wrapper, at the threshold they do.
    fn assert_threshold(threshold: usize, wrapper_len: usize) {
        assert!((threshold - 1) * STRICT_DIRECTIVE.len() <= wrapper_len);
        assert!(threshold * STRICT_DIRECTIVE.len() > wrapper_len);
    }

    #[test]
    fn strict_thresholds_match_wrapper_sizes() {
        assert_threshold(
            MIXED_STRICT_THRESHOLD,
            MIXED_ARROW_PREFIX.len() + MIXED_SUFFIX.len(),
        );
        assert_threshold(
            MIXED_STRICT_THRESHOLD,
            MIXED_FUNCTION_PREFIX.len() + MIXED_SUFFIX.len(),
        );
        assert_threshold(
            ALL_STRICT_ARROW_THRESHOLD,
            ALL_STRICT_ARROW_PREFIX.len() + ALL_STRICT_SUFFIX.len(),
        );
        assert_threshold(
            ALL_STRICT_FUNCTION_THRESHOLD,
            ALL_STRICT_FUNCTION_PREFIX.len() + ALL_STRICT_SUFFIX.len(),
        );
    }

    /// A strict factory `s` carries a recorded directive, a non-strict one `n` does not.
    fn item(id: u64, strict: bool) -> CodeModuleIdAndPath {
        let mut code = CodeBuilder::new(false, SourceMapGenerationOptions::NONE);
        if strict {
            code += "(()=>{";
            code.push_strict_directive();
            code += "s})";
        } else {
            code += "(()=>{n})";
        }
        CodeModuleIdAndPath {
            id: ModuleId::Number(id),
            loader: None,
            code: ReadRef::new_owned(code.build()),
            path: Default::default(),
            strict,
        }
    }

    fn write(items: &[CodeModuleIdAndPath]) -> String {
        let mode = strict_factory_mode(items, true);
        let wrapper = strict_chunk_wrapper(mode, true);
        let mut code = CodeBuilder::new(false, SourceMapGenerationOptions::NONE);
        if let Some((prefix, _)) = wrapper {
            code += prefix;
        }
        code += "[";
        write_module_factories(&mut code, items, mode, true).unwrap();
        code += "]";
        if let Some((_, suffix)) = wrapper {
            code += suffix;
        }
        code.build().source_code().to_str().unwrap().into_owned()
    }

    #[test]
    fn only_pool_repeated_paths_within_adjacent_loader_runs() {
        use crate::async_chunk::module::LoaderPaths;

        let loader = |id, count| {
            let paths: Vec<_> = (0..count)
                .map(|n| turbo_rcstr::RcStr::from(format!("shared-dependency-{n}.js")))
                .collect();
            let mut code = CodeBuilder::new(false, SourceMapGenerationOptions::NONE);
            write!(code, "(()=>{{}})/*{}*/", StringifyJs(&paths)).unwrap();
            CodeModuleIdAndPath {
                loader: Some(ReadRef::new_owned(LoaderPaths {
                    target: ModuleId::Number(id + 10),
                    paths,
                    can_share: true,
                })),
                code: ReadRef::new_owned(code.build()),
                ..item(id, false)
            }
        };
        let mixed = write(&[
            item(1, true),
            item(2, true),
            item(3, true),
            loader(4, 32),
            loader(5, 32),
            item(6, false),
            loader(7, 32),
            loader(8, 32),
        ]);
        assert_eq!(mixed.matches("shared-dependency-0.js").count(), 2);
        let (before, after) = mixed.split_once(",6,(()=>{n}),").unwrap();
        assert!(before.contains("parentImport(14)"));
        assert!(after.contains("parentImport(18)"));
        let small = write(&[loader(1, 2), loader(2, 2)]);
        assert_eq!(small.matches("shared-dependency-0.js").count(), 2);
        let separate = write(&[loader(1, 32), item(2, false), loader(3, 32)]);
        assert_eq!(separate.matches("shared-dependency-0.js").count(), 2);
    }

    #[test]
    fn layouts() {
        assert_eq!(write(&[]), "[]");
        assert_eq!(
            write(&[item(1, false), item(2, false)]),
            "[1,(()=>{n}),2,(()=>{n})]"
        );
        // Below the thresholds, strict factories keep their own directives.
        assert_eq!(
            write(&[item(1, true), item(2, false)]),
            "[1,(()=>{\"use strict\";s}),2,(()=>{n})]"
        );
        assert_eq!(write(&[item(1, true)]), "[1,(()=>{\"use strict\";s})]");
        // In a strict wrapper, they don't.
        assert_eq!(
            write(&[item(1, true), item(2, true), item(3, true), item(4, false)]),
            "[(()=>{\"use strict\";return[1,(()=>{s}),2,(()=>{s}),3,(()=>{s})]})(),4,(()=>{n})]"
        );
        assert_eq!(
            write(&[item(1, true), item(2, true)]),
            "(()=>{\"use strict\";[1,(()=>{s}),2,(()=>{s})]})()"
        );
    }
}
