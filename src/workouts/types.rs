//! The names of workout types: `running` reads "Løping" in Norwegian and
//! "Running" in English. The raw type is what the source sends (Garmin's
//! `activityType`, or what the person picks); a type the catalog does not
//! know is shown as it came.

use vole_kit::i18n::{self, Lang};

/// The types the catalog names (`workout_type.<type>`), in the order the
/// "Log a workout" form lists them: the common ones, with Garmin's own keys
/// (`indoor_cardio`, `skate_skiing_ws`, …). `other` is last.
pub const KNOWN: &[&str] = &[
    "running",
    "trail_running",
    "treadmill_running",
    "walking",
    "hiking",
    "cycling",
    "road_biking",
    "mountain_biking",
    "indoor_cycling",
    "virtual_ride",
    "gravel_cycling",
    "lap_swimming",
    "open_water_swimming",
    "cross_country_skiing_ws",
    "skate_skiing_ws",
    "resort_skiing_snowboarding_ws",
    "strength_training",
    "cardio",
    "indoor_cardio",
    "hiit",
    "yoga",
    "pilates",
    "elliptical",
    "indoor_rowing",
    "fitness_equipment",
    "other",
];

/// The name of the raw type `raw` in the current language.
pub fn type_label(raw: &str) -> String {
    type_label_in(i18n::current(), raw)
}

/// The name of the raw type `raw` in `lang`: the catalog's
/// `workout_type.<raw in lowercase>`, or `raw` (trimmed) when there is none.
pub fn type_label_in(lang: Lang, raw: &str) -> String {
    let raw = raw.trim();
    let key = format!("workout_type.{}", raw.to_lowercase());
    match i18n::lookup(lang, &key) {
        Some(label) => label.to_string(),
        None => raw.to_string(),
    }
}

/// The description of a workout entry: the type's name, then ` – ` and the
/// workout's name when it has one that is not just the type again.
pub fn description_in(lang: Lang, raw_type: &str, name: &str) -> String {
    let label = type_label_in(lang, raw_type);
    let name = name.trim();
    if name.is_empty()
        || name.eq_ignore_ascii_case(&label)
        || name.eq_ignore_ascii_case(raw_type.trim())
    {
        label
    } else {
        format!("{label} – {name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_types_have_names_in_both_languages() {
        crate::install();
        for raw in KNOWN {
            let en = type_label_in(Lang::EN, raw);
            let nb = type_label_in(Lang::NB, raw);
            assert_ne!(en, *raw, "{raw} has no English name");
            assert_ne!(nb, *raw, "{raw} has no Norwegian name");
        }
    }

    #[test]
    fn labels_and_descriptions() {
        crate::install();
        assert_eq!(type_label_in(Lang::NB, "running"), "Løping");
        assert_eq!(type_label_in(Lang::NB, "Running"), "Løping");
        assert_eq!(type_label_in(Lang::EN, "running"), "Running");
        assert_eq!(type_label_in(Lang::NB, "kitesurfing"), "kitesurfing");
        assert_eq!(type_label_in(Lang::NB, " a.b "), "a.b");
        assert_eq!(description_in(Lang::NB, "running", ""), "Løping");
        assert_eq!(description_in(Lang::NB, "running", "løping"), "Løping");
        assert_eq!(description_in(Lang::NB, "running", "running"), "Løping");
        assert_eq!(
            description_in(Lang::NB, "running", "Testløp"),
            "Løping – Testløp"
        );
    }
}
