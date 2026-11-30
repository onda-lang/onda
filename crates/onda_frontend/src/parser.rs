use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use pest::error::{ErrorVariant, LineColLocation};
use pest::iterators::Pair;
use pest::pratt_parser::{Assoc, Op, PrattParser};
use pest::Parser;
use pest_derive::Parser;

use crate::ast::{
    ArrayElemType, ArrayTypeSpec, AssertDecl, AssignTarget, BinaryOp, Block, BlockExec,
    BufferBlock, BufferChannels, BufferDecl, BufferElemType, BufferType, BuiltinFn, CallArg,
    CallTypeArg, CmpOp, ConstDecl, ConstType, DeclRange, DeclType, DelegateBlock, DelegateDef,
    EnumDef, EnumMember, EventBlock, EventDef, EventParamDecl, EventParamType, Expr, FieldType,
    FnParamDecl, FnParamType, FunctionDef, GraphBlock, GraphEdge, GraphEndpoint, GraphRate,
    InitBlock, LogicalOp, OutputTiming, ParamBlock, ParamControl, ParamDecl, ParamScale, PortBlock,
    PortDecl, PrimitiveType, ProcessorDef, Program, SampleBlock, SourceLoc, Span, Stmt, StructDef,
    StructField, TaskBlock, TaskDef, TupleAssignTarget, WhenBinding, WhenDef, WhenTarget,
    INTERNAL_BARE_RETURN_FN, INTERNAL_BUFFER_READ2_FN, INTERNAL_BUFFER_READ3_FN,
    INTERNAL_BUFFER_READ_CHANNEL_FN, INTERNAL_BUFFER_WRITE2_FN, INTERNAL_BUFFER_WRITE3_FN,
    INTERNAL_BUFFER_WRITE_CHANNEL_FN, INTERNAL_TASK_AWAIT_FN, INTERNAL_TASK_YIELD_FN,
    METHOD_RECEIVER_ARG, PARAM_DOMAIN_POSITIONAL_FIELDS, PARAM_SCALES,
};
use crate::diagnostics::Diagnostic;

const PROC_FIELD_SENTINEL_PREFIX: &str = "__onda_proc_field__";
const PROC_FIELD_SENTINEL_ARG: &str = "__onda_proc_field";
const PROC_CACHED_FIELD_ARG: &str = "__onda_proc_cached_field";
const PROC_INDEX_CALL_SENTINEL: &str = "__onda_proc_index_call";
const PROC_INDEX_BASE_ARG: &str = "__onda_proc_index_base";
const PROC_INDEX_EXPR_ARG: &str = "__onda_proc_index_expr";
const GRAPH_PROC_ARRAY_FIELD_INDEX_SENTINEL: &str = "__onda_graph_proc_array_field_index";
const GRAPH_PROC_FIELD_INDEX_EXPR_ARG: &str = "__onda_proc_field_index_expr";
const STRUCT_ARRAY_FIELD_INDEX_SENTINEL: &str = "__onda_struct_array_field_index";
const SAFI_BASE_ARG: &str = "__safi_base";
const SAFI_IDX_ARG: &str = "__safi_idx";
const SAFI_FIELD_ARG: &str = "__safi_field";
const SAFI_FIELD_IDX_ARG: &str = "__safi_field_idx";
const STDLIB_AUTO_IMPORT_MODULES: &[&str] = &["std/prelude"];
const STDLIB_MODULE_PREFIX: &str = "std/";

pub const LANGUAGE_KEYWORDS: &[&str] = &[
    "import",
    "include",
    "ins",
    "inputs",
    "outs",
    "outputs",
    "kouts",
    "params",
    "kins",
    "events",
    "event",
    "delegates",
    "delegate",
    "when",
    "tasks",
    "task",
    "buffers",
    "init",
    "block",
    "sample",
    "graph",
    "latency",
    "config",
    "const",
    "def",
    "struct",
    "enum",
    "proc",
    "processor",
    "namespace",
    "use",
    "pub",
    "as",
    "private",
    "pin",
    "if",
    "elif",
    "else",
    "for",
    "in",
    "while",
    "loop",
    "break",
    "continue",
    "return",
    "await",
    "yield",
    "assert",
    "print",
    "true",
    "false",
];

pub const RESERVED_IDENTIFIER_WORDS: &[&str] = &[
    "while", "break", "continue", "private", "pin", "as", "pub", "config", "print",
];

#[derive(Parser)]
#[grammar = "grammar.pest"]
struct OndaParser;

mod formatting;
pub use formatting::format_source;
mod loading_support;
mod module_loading;
mod preprocess;

use module_loading::{parse_loc_from_raw, stmt_loc_from_pair};

mod type_helpers;
pub use module_loading::{
    absolute_lexical_path, ensure_no_symlink_components, inject_auto_std_math,
    inject_auto_std_prelude, load_program_file, load_program_file_from_snapshot,
    load_program_file_from_virtual_sources, load_program_file_with_overlays,
    normalize_path_lexically, parse_namespace_ref_text_ast, parse_program, parse_program_file,
    parse_program_file_from_virtual_sources, parse_program_file_with_overlays,
    parse_program_with_path, parse_stdlib_module, rewrite_source_references, LoadError, LoadResult,
    LoadedProgram, SourceDocument, SourceManifest, SourceReferenceKind, SourceReferenceRewrite,
    SourceResolution, UnresolvedSourceResolution,
};
use type_helpers::*;

/// Parse source scalar type arguments, including qualified namespace-template types.
pub fn parse_type_arguments_text_ast(text: &str) -> Result<Vec<CallTypeArg>, Vec<Diagnostic>> {
    let text = text.trim();
    let mut pairs = OndaParser::parse(Rule::generic_type_arg_list, text)
        .map_err(|error| vec![diag_from_pest_error(error)])?;
    let pair = pairs.next().expect("generic type argument list");
    if pair.as_span().end() != text.len() {
        return Err(vec![syntax_at_pair(
            &pair,
            "unexpected text after type arguments",
        )]);
    }
    expr_stmt::parse_generic_type_arg_list(pair)
}

pub fn stdlib_module_source(module: &str) -> Option<&'static str> {
    loading_support::builtin_std_module_source(module)
}

pub fn stdlib_module_names() -> impl Iterator<Item = &'static str> {
    loading_support::builtin_std_module_names()
}

pub fn is_language_keyword(name: &str) -> bool {
    LANGUAGE_KEYWORDS.contains(&name)
}

pub fn language_type_names() -> impl Iterator<Item = &'static str> {
    PrimitiveType::ALL
        .into_iter()
        .map(|ty| match ty.name() {
            std::borrow::Cow::Borrowed(name) => name,
            _ => unreachable!(),
        })
        .chain(std::iter::once("buffer"))
}

pub fn is_language_type_name(name: &str) -> bool {
    PrimitiveType::is_name(name) || name == "buffer"
}

pub fn is_reserved_identifier(name: &str) -> bool {
    RESERVED_IDENTIFIER_WORDS.contains(&name)
}

pub fn is_reserved_word(name: &str) -> bool {
    is_language_keyword(name) || is_language_type_name(name)
}

mod expr_stmt;
use expr_stmt::*;
mod place_parsing;
use place_parsing::*;

mod block_parsing;
use block_parsing::*;

fn diag_from_pest_error(err: pest::error::Error<Rule>) -> Diagnostic {
    let (line, column, end_line, end_column) = match err.line_col {
        LineColLocation::Pos((line, col)) => (line, col, line, col.saturating_add(1)),
        LineColLocation::Span((line, col), (end_line, end_col)) => (line, col, end_line, end_col),
    };
    let loc = parse_loc_from_raw(line, column, end_line, end_column);
    Diagnostic::syntax_at(format_pest_error_message(&err), &loc)
}

fn format_pest_error_message(err: &pest::error::Error<Rule>) -> String {
    match &err.variant {
        ErrorVariant::ParsingError {
            positives,
            negatives,
        } => {
            let mut parts = Vec::new();
            if !negatives.is_empty() {
                parts.push(format!("unexpected {}", format_rule_list(negatives)));
            }
            if !positives.is_empty() {
                parts.push(format!("expected {}", format_rule_list(positives)));
            }
            if parts.is_empty() {
                "parse error".to_owned()
            } else {
                parts.join("; ")
            }
        }
        ErrorVariant::CustomError { message } => message.clone(),
    }
}

fn format_rule_list(rules: &[Rule]) -> String {
    match rules {
        [] => String::new(),
        [rule] => format!("{rule:?}"),
        [first, second] => format!("{first:?} or {second:?}"),
        [head @ .., last] => {
            let mut text = head
                .iter()
                .map(|rule| format!("{rule:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            text.push_str(&format!(", or {last:?}"));
            text
        }
    }
}

pub(super) fn syntax_at_pair(pair: &Pair<'_, Rule>, message: impl Into<String>) -> Diagnostic {
    let message = message.into();
    let loc: SourceLoc = stmt_loc_from_pair(pair).into();
    if loc.is_zero() {
        Diagnostic::syntax(message, 0, 0)
    } else {
        Diagnostic::syntax_at(message, &loc)
    }
}

fn validate_numeric_literals(pair: &Pair<'_, Rule>) -> Result<(), Vec<Diagnostic>> {
    let mut errors = Vec::new();
    let mut pending = vec![pair.clone()];
    while let Some(pair) = pending.pop() {
        if matches!(pair.as_rule(), Rule::number | Rule::signed_number) {
            let signed = pair.as_rule() == Rule::signed_number;
            let number = if signed {
                pair.clone()
                    .into_inner()
                    .next()
                    .expect("signed_number rule must contain a number")
            } else {
                pair.clone()
            };
            let text = number.as_str();
            let valid = if text.contains('.') {
                text.parse::<f64>().is_ok_and(f64::is_finite)
            } else if signed {
                text.parse::<u64>()
                    .is_ok_and(|magnitude| magnitude <= (i64::MAX as u64) + 1)
            } else {
                text.parse::<i64>().is_ok()
            };
            if !valid {
                let kind = if text.contains('.') {
                    "floating-point"
                } else {
                    "integer"
                };
                errors.push(syntax_at_pair(
                    &pair,
                    format!("{kind} literal is out of range"),
                ));
            }
        } else {
            pending.extend(pair.into_inner());
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

pub(super) fn pair_symbol_text(pair: &Pair<'_, Rule>) -> String {
    pair.as_str().trim().to_owned()
}

pub(super) fn syntax_at_loc(loc: impl Into<SourceLoc>, message: impl Into<String>) -> Diagnostic {
    let message = message.into();
    let loc = loc.into();
    if loc.is_zero() {
        Diagnostic::syntax(message, 0, 0)
    } else {
        Diagnostic::syntax_at(message, &loc)
    }
}

#[cfg(test)]
mod tests;
