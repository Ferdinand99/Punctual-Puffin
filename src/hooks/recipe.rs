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

/// How many times an automation tries its call before it gives up.
pub const TRIES: u32 = 5;
/// The seconds an automation waits between two tries.
pub const RETRY_DELAY_S: u32 = 30;
/// The `response_variable` that holds Puffin's answer to a try.
const ANSWER: &str = "puffin_answer";

/// An automation's `actions:` items (indented to sit under `    actions:`):
/// calls `action` with `data` (keys and values already quoted for YAML)
/// and tries again until Puffin itself answers, at most [`TRIES`] times,
/// [`RETRY_DELAY_S`] seconds apart. Home Assistant's `rest_command` never
/// retries by itself, and a call made while Puffin restarts would be lost.
/// A repeat is harmless: every event carries its own time and id, and a
/// workout list is matched by id.
///
/// How an answer is read (`rest_command` hands back every HTTP answer, 4xx
/// and 5xx included, with JSON bodies as a mapping and other bodies as
/// text):
/// - below 400: Puffin took the call; the run ends.
/// - a 4xx other than 429 with a JSON body: Puffin refused the call (a
///   revoked key, an unknown zone, …); trying again would not help, so the
///   run ends as an error and Home Assistant's trace flags it. Puffin's own
///   4xx always carry its JSON error body.
/// - anything else is no answer from Puffin, so it tries again: no answer
///   at all (`continue_on_error` keeps the run going when the call cannot
///   connect or times out, and leaves the answer unset), 429, 5xx, and a
///   4xx with a text body, which is a reverse proxy's own page while Puffin
///   restarts (a 404 "page not found", for example).
///
/// After the last try the run stops as an error.
pub(crate) fn retried_call(action: &str, data: &[(&str, String)]) -> String {
    let mut call = format!(
        "            - action: {action}
              continue_on_error: true
              response_variable: {ANSWER}
"
    );
    if !data.is_empty() {
        call.push_str("              data:\n");
        for (key, value) in data {
            call.push_str(&format!("                {key}: {value}\n"));
        }
    }
    let answered = format!("{ANSWER} is defined and {ANSWER}.status is defined");
    format!(
        "      # Up to {TRIES} tries, {RETRY_DELAY_S} seconds apart, until Puffin itself answers.
      # No answer, 429, 5xx or a proxy's own error page (while Puffin
      # restarts, for example) means try again; trying again is harmless,
      # as Puffin knows a call it has already taken. A refusal from Puffin
      # ends the run as an error, so the trace shows it.
      - repeat:
          count: {TRIES}
          sequence:
{call}            - if:
                - \"{{{{ {answered} and {ANSWER}.status < 400 }}}}\"
              then:
                - stop: \"Puffin answered\"
            - if:
                - \"{{{{ {answered} and {ANSWER}.status < 500 and {ANSWER}.status != 429 and {ANSWER}.content is mapping }}}}\"
              then:
                - stop: \"Puffin refused the call\"
                  error: true
            - if:
                - \"{{{{ repeat.index < {TRIES} }}}}\"
              then:
                - delay: {RETRY_DELAY_S}
      - stop: \"Puffin could not be reached\"
        error: true
"
    )
}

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
