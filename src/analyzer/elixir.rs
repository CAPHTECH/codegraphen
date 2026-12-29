//! Tree-sitter based Elixir analyzer.
//!
//! Phase A Hole stub: Phase B replaces the body with a full implementation
//! conforming to [`crate::analyzer::elixir_spec::ElixirExtractor`].

use crate::analyzer::elixir_spec::{ElixirExtractor, ELIXIR_EXTENSIONS, ELIXIR_LANGUAGE_ID};
use crate::analyzer::LanguageAnalyzer;
use crate::error::Result;
use crate::model::ExtractedFile;

/// Extracts Elixir (`.ex`, `.exs`) modules, structs, protocols, implementations,
/// functions/macros/guards/delegates with canonical `name/arity`, lexical directives,
/// attributes, and ExUnit tests.
#[derive(Clone, Debug, Default)]
pub struct ElixirAnalyzer;

impl ElixirAnalyzer {
    /// Creates a new Elixir analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl ElixirExtractor for ElixirAnalyzer {
    fn extract_elixir_file(&self, _rel_path: &str, _source: &str) -> Result<ExtractedFile> {
        todo!("ASSUMPTION_NEEDED: Phase B implementation pending")
    }
}

impl LanguageAnalyzer for ElixirAnalyzer {
    fn language_id(&self) -> &'static str {
        ELIXIR_LANGUAGE_ID
    }

    fn extensions(&self) -> &'static [&'static str] {
        ELIXIR_EXTENSIONS
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        self.extract_elixir_file(rel_path, source)
    }
}
