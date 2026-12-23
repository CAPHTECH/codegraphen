//! Multi-language analyzer trait and registry.

pub mod common;
pub mod go;
pub mod kotlin;
pub mod php;
pub mod python;
pub mod rust;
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

    /// Creates a registry populated with all built-in language analyzers.
    #[must_use]
    pub fn with_defaults() -> Self {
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
            .find(|analyzer| analyzer.extensions().contains(&ext))
            .map(AsRef::as_ref)
    }
}
