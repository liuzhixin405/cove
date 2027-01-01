//! Environment variables that must never reach the programs the model runs: the API key
//! cove itself uses. `COVE_API_KEY` always; on startup and reload the variable the key came
//! from (`DEEPSEEK_API_KEY` and the like) is added. Other providers' variables are left
//! alone: the user's own scripts and tests may need them.

use std::sync::Mutex;

const ALWAYS: &str = "COVE_API_KEY";

static REGISTERED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Registers where the key in use came from (`Settings::key_source`): an environment
/// variable name, or `config` (a key in the config file is no variable to remove).
/// Earlier sources stay protected: a background agent may still use them.
pub fn protect_key_source(source: &str) {
    let mut names = REGISTERED.lock().unwrap_or_else(|e| e.into_inner());
    for name in registered_from(source) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
}

fn registered_from(source: &str) -> Vec<String> {
    let source = source.trim();
    let is_variable = !source.is_empty()
        && source != "config"
        && source != ALWAYS
        && source
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if is_variable {
        vec![source.to_owned()]
    } else {
        Vec::new()
    }
}

/// The variables to remove from a child's environment.
pub fn protected() -> Vec<String> {
    let mut names = vec![ALWAYS.to_owned()];
    let registered = REGISTERED.lock().unwrap_or_else(|e| e.into_inner());
    names.extend(registered.iter().cloned());
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_key_source_keeps_both_out_of_child_environments() {
        protect_key_source("COVE_TEST_FIRST_KEY");
        protect_key_source("COVE_TEST_SECOND_KEY");
        protect_key_source("COVE_TEST_FIRST_KEY");
        let names = protected();
        assert_eq!(
            names.iter().filter(|k| *k == "COVE_TEST_FIRST_KEY").count(),
            1
        );
        assert!(names.iter().any(|k| k == "COVE_TEST_SECOND_KEY"));
    }

    #[test]
    fn the_key_in_use_is_protected_and_a_config_key_adds_nothing() {
        assert_eq!(registered_from("DEEPSEEK_API_KEY"), ["DEEPSEEK_API_KEY"]);
        assert!(registered_from("config").is_empty());
        assert!(registered_from("COVE_API_KEY").is_empty());
        assert!(registered_from("").is_empty());
        assert!(registered_from("not a variable").is_empty());
        assert!(protected().contains(&"COVE_API_KEY".to_owned()));
    }
}
