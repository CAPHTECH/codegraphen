//! Multi-language analyzer trait and registry.

pub mod c;
pub mod common;
pub mod cpp;
pub mod csharp;
pub mod elixir;
pub(crate) mod elixir_ast;
pub mod elixir_conformance;
pub(crate) mod elixir_conformance_extra;
pub(crate) mod elixir_conformance_lexical_a;
pub(crate) mod elixir_conformance_lexical_b;
pub(crate) mod elixir_conformance_lexical_c;
pub(crate) mod elixir_decls;
pub(crate) mod elixir_directives;
pub(crate) mod elixir_expr;
pub(crate) mod elixir_patterns;
pub mod elixir_spec;
pub mod go;
pub mod java;
pub mod kotlin;
pub mod php;
pub mod python;
pub mod rust;
pub(crate) mod rust_use;
pub mod spec;
pub mod swift;
pub mod typescript;

use crate::error::Result;
use crate::model::ExtractedFile;
use std::path::Path;

/// Language-specific extractor that parses a source file into symbols and relations.
pub trait LanguageAnalyzer: Send + Sync {
    /// Stable language identifier (for example `"rust"`).
    fn language_id(&self) -> &'static str;

    /// File extensions handled by this analyzer without leading dots (for example `&["rs"]`).
    fn extensions(&self) -> &'static [&'static str];

    /// Returns true when this analyzer handles `ext` (without leading dot).
    fn matches_extension(&self, ext: &str) -> bool {
        self.extensions()
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(ext))
    }

    /// Parses `source` at repository-relative `rel_path` and extracts symbols and relations.
    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile>;
}

/// Registry dispatching source files to registered [`LanguageAnalyzer`] implementations.
#[derive(Default)]
pub struct AnalyzerRegistry {
    analyzers: Vec<Box<dyn LanguageAnalyzer>>,
}

impl AnalyzerRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a registry populated with all built-in code and default spec/doc analyzers.
    #[must_use]
    pub fn with_defaults() -> Self {
        let defaults: Vec<String> = crate::config::DEFAULT_SPEC_EXTENSIONS
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        Self::with_spec_extensions(&defaults)
    }

    /// Creates a registry with all built-in code analyzers plus Markdown and
    /// generic specification/DSL analyzers for `spec_extensions`.
    #[must_use]
    pub fn with_spec_extensions(spec_extensions: &[String]) -> Self {
        let mut registry = Self::new();
        registry.register(Box::new(rust::RustAnalyzer::new()));
        registry.register(Box::new(typescript::TypeScriptAnalyzer::new()));
        registry.register(Box::new(typescript::TsxAnalyzer::new()));
        registry.register(Box::new(typescript::JavaScriptAnalyzer::new()));
        registry.register(Box::new(python::PythonAnalyzer::new()));
        registry.register(Box::new(go::GoAnalyzer::new()));
        registry.register(Box::new(kotlin::KotlinAnalyzer::new()));
        registry.register(Box::new(swift::SwiftAnalyzer::new()));
        registry.register(Box::new(php::PhpAnalyzer::new()));
        registry.register(Box::new(java::JavaAnalyzer::new()));
        registry.register(Box::new(c::CAnalyzer::new()));
        registry.register(Box::new(cpp::CppAnalyzer::new()));
        registry.register(Box::new(csharp::CSharpAnalyzer::new()));
        registry.register(Box::new(elixir::ElixirAnalyzer::new()));
        registry.register(Box::new(spec::MarkdownAnalyzer::new()));
        let non_md: Vec<String> = spec_extensions
            .iter()
            .filter(|e| !e.eq_ignore_ascii_case("md"))
            .cloned()
            .collect();
        if !non_md.is_empty() {
            registry.register(Box::new(spec::GenericSpecAnalyzer::new(non_md)));
        }
        registry
    }

    /// Registers a language analyzer.
    pub fn register(&mut self, analyzer: Box<dyn LanguageAnalyzer>) {
        self.analyzers.push(analyzer);
    }

    /// Looks up an analyzer matching `path`'s file extension.
    #[must_use]
    pub fn analyzer_for_path(&self, path: &Path) -> Option<&dyn LanguageAnalyzer> {
        let ext = path.extension()?.to_str()?;
        self.analyzers
            .iter()
            .find(|analyzer| analyzer.matches_extension(ext))
            .map(AsRef::as_ref)
    }
}
