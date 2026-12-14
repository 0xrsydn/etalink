//! Names from before the project was renamed from "artifact sharing" to
//! Etalink.
//!
//! An installation set up under the old name keeps working: wherever the
//! programs read an `ETALINK_*` environment variable, they read the matching
//! `ARTIFACT_*` variable when the new one is not set. The new name always wins.
//! Nothing here is a credential check; it only decides which variable is read.

/// Prefix of the environment variables the programs read.
pub const VARIABLE_PREFIX: &str = "ETALINK_";

/// Prefix of the same variables before the rename.
pub const LEGACY_VARIABLE_PREFIX: &str = "ARTIFACT_";

/// The old name of the variable `name`, when it had one.
///
/// `ETALINK_CONFIG` was `ARTIFACT_SHARING_CONFIG`; every other `ETALINK_X` was
/// `ARTIFACT_X`. A name without the prefix has no old name.
#[must_use]
pub fn legacy_variable(name: &str) -> Option<String> {
    if name == "ETALINK_CONFIG" {
        return Some("ARTIFACT_SHARING_CONFIG".to_owned());
    }
    name.strip_prefix(VARIABLE_PREFIX)
        .filter(|rest| !rest.is_empty())
        .map(|rest| format!("{LEGACY_VARIABLE_PREFIX}{rest}"))
}

/// Reads `name` through `source`, then its old name.
///
/// Returns the value and the name it was read from, so a diagnostic can name
/// the variable the operator actually set. A new variable that is set, even to
/// an empty string, hides the old one.
pub fn variable_with(
    name: &str,
    source: &dyn Fn(&str) -> Option<String>,
) -> Option<(String, String)> {
    if let Some(value) = source(name) {
        return Some((value, name.to_owned()));
    }
    let legacy = legacy_variable(name)?;
    source(&legacy).map(|value| (value, legacy))
}

/// [`variable_with`] over the process environment, without the name.
///
/// A value that is not valid UTF-8 counts as not set.
#[must_use]
pub fn variable(name: &str) -> Option<String> {
    variable_with(name, &|name| std::env::var(name).ok()).map(|(value, _)| value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn maps_new_names_to_old_names() {
        assert_eq!(
            legacy_variable("ETALINK_TOKEN").as_deref(),
            Some("ARTIFACT_TOKEN")
        );
        assert_eq!(
            legacy_variable("ETALINK_S3_ACCESS_KEY_ID").as_deref(),
            Some("ARTIFACT_S3_ACCESS_KEY_ID")
        );
        assert_eq!(
            legacy_variable("ETALINK_CONFIG").as_deref(),
            Some("ARTIFACT_SHARING_CONFIG")
        );
    }

    #[test]
    fn other_names_have_no_old_name() {
        for name in [
            "HOME",
            "ETALINK_",
            "ARTIFACT_TOKEN",
            "etalink_token",
            "XETALINK_TOKEN",
        ] {
            assert_eq!(legacy_variable(name), None, "{name}");
        }
    }

    #[test]
    fn new_name_wins_and_old_name_is_the_fallback() {
        let both = [("ETALINK_TOKEN", "new"), ("ARTIFACT_TOKEN", "old")];
        assert_eq!(
            variable_with("ETALINK_TOKEN", &source(&both)),
            Some(("new".to_owned(), "ETALINK_TOKEN".to_owned()))
        );
        let old = [("ARTIFACT_TOKEN", "old")];
        assert_eq!(
            variable_with("ETALINK_TOKEN", &source(&old)),
            Some(("old".to_owned(), "ARTIFACT_TOKEN".to_owned()))
        );
        assert_eq!(variable_with("ETALINK_TOKEN", &source(&[])), None);
    }

    #[test]
    fn an_empty_new_value_still_hides_the_old_one() {
        let pairs = [("ETALINK_MODE", ""), ("ARTIFACT_MODE", "direct")];
        assert_eq!(
            variable_with("ETALINK_MODE", &source(&pairs)),
            Some((String::new(), "ETALINK_MODE".to_owned()))
        );
    }

    #[test]
    fn a_name_without_the_prefix_is_read_as_given_only() {
        let pairs = [("ARTIFACT_R2_KEY", "old")];
        assert_eq!(variable_with("TEST_R2_KEY", &source(&pairs)), None);
    }
}
