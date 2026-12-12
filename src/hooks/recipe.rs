//! What the Home Assistant recipes have in common: each recipe is a
//! [package](https://www.home-assistant.io/docs/configuration/packages/), a
//! file of its own in the `packages` folder, so recipes never overwrite
//! each other.
//!
//! Home Assistant reads `configuration.yaml` as one YAML document, where a
//! second top-level `rest_command:` silently replaces the first. A package
//! file has its own `rest_command:` and `automation:`, which Home Assistant
//! adds to the ones in `configuration.yaml` and in the other packages, as
//! long as the names differ. That is why every name in a recipe carries the
//! person's slug (and, for a zone, the zone's id).

/// The lines that make Home Assistant read the `packages` folder, put into
/// `configuration.yaml` once for all recipes.
pub const PACKAGES_LINES: &str = "homeassistant:\n  packages: !include_dir_named packages\n";

/// A recipe: a line for `secrets.yaml` and a package file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipe {
    /// The `secrets.yaml` line, with a placeholder for the key and a comment.
    pub secret: String,
    /// The package file's path, `packages/<name>.yaml`; the name is a
    /// lowercase slug, as Home Assistant wants for a package.
    pub file: String,
    /// The package file's content: its `rest_command:` and `automation:`.
    pub package: String,
}

impl Recipe {
    /// The lines for `configuration.yaml` (the same for every recipe).
    pub fn configuration(&self) -> &'static str {
        PACKAGES_LINES
    }

    /// The whole recipe as one text, each part under a comment that says
    /// where it goes.
    pub fn text(&self) -> String {
        format!(
            "# configuration.yaml, once for all recipes (skip it when it is there already;
# under an existing homeassistant: section, add only the packages: line)
{PACKAGES_LINES}
# secrets.yaml
{secret}

# {file} (a new file in the packages folder next to configuration.yaml,
# then restart Home Assistant)
{package}",
            secret = self.secret,
            file = self.file,
            package = self.package,
        )
    }
}
