//! Helpers for valued FFmpeg options. Repeated mappings remain ordered.

pub fn values<'a>(arguments: &'a [String], option: &str) -> Vec<&'a str> {
    arguments
        .windows(2)
        .filter(|pair| pair[0] == option)
        .map(|pair| pair[1].as_str())
        .collect()
}

pub fn value<'a>(arguments: &'a [String], option: &str) -> Option<&'a str> {
    arguments
        .windows(2)
        .rev()
        .find(|pair| pair[0] == option)
        .map(|pair| pair[1].as_str())
}

pub fn matches_scope(argument: &str, option: &str) -> bool {
    argument == option
        || argument
            .strip_prefix(option)
            .is_some_and(|suffix| suffix.starts_with(':'))
}

/// Remove valued options in one pass. Callers must not include valueless flags.
pub fn remove_where(arguments: &mut Vec<String>, matches: impl Fn(&str) -> bool) {
    let mut skip_value = false;
    arguments.retain(|argument| {
        if skip_value {
            skip_value = false;
            false
        } else if matches(argument) {
            skip_value = true;
            false
        } else {
            true
        }
    });
}

pub fn remove(arguments: &mut Vec<String>, option: &str) {
    remove_where(arguments, |argument| matches_scope(argument, option));
}

pub fn set(arguments: &mut Vec<String>, option: &str, value: String) {
    remove_where(arguments, |argument| argument == option);
    arguments.extend([option.to_owned(), value]);
}

pub fn set_optional(arguments: &mut Vec<String>, option: &str, value: Option<&str>) {
    remove_where(arguments, |argument| argument == option);
    if let Some(value) = value {
        arguments.extend([option.to_owned(), value.to_owned()]);
    }
}

pub fn dictionary_value<'a>(arguments: &'a [String], option: &str, key: &str) -> Option<&'a str> {
    value(arguments, option)?
        .split(':')
        .rev()
        .find_map(|entry| {
            let (entry_key, value) = entry.split_once('=')?;
            (entry_key == key).then_some(value)
        })
}

pub fn set_dictionary_value(
    arguments: &mut Vec<String>,
    option: &str,
    key: &str,
    replacement: Option<&str>,
) {
    let mut entries = value(arguments, option)
        .unwrap_or_default()
        .split(':')
        .filter(|entry| {
            !entry.is_empty()
                && entry
                    .split_once('=')
                    .is_none_or(|(entry_key, _)| entry_key != key)
        })
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if let Some(value) = replacement {
        entries.push(format!("{key}={value}"));
    }
    let value = (!entries.is_empty()).then(|| entries.join(":"));
    set_optional(arguments, option, value.as_deref());
}

pub fn set_scoped_values(arguments: &mut Vec<String>, option: &str, replacement: &str) {
    let mut found = false;
    for index in 0..arguments.len().saturating_sub(1) {
        if matches_scope(&arguments[index], option) {
            arguments[index + 1] = replacement.to_owned();
            found = true;
        }
    }
    if !found {
        set(arguments, option, replacement.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn managed_overrides_remove_duplicates_without_reordering_maps() {
        let mut arguments = args(&[
            "-map", "0", "-crf", "20", "-map", "-0:a", "-crf", "28", "-map", "0:a:1",
        ]);
        assert_eq!(value(&arguments, "-crf"), Some("28"));
        set(&mut arguments, "-crf", "23".to_owned());
        assert_eq!(values(&arguments, "-crf"), vec!["23"]);
        assert_eq!(values(&arguments, "-map"), vec!["0", "-0:a", "0:a:1"]);
    }

    #[test]
    fn scoped_removal_preserves_similarly_named_options() {
        let mut arguments = args(&["-ac", "2", "-ac:a:1", "6", "-acodec", "aac", "-c:v", "copy"]);
        remove(&mut arguments, "-ac");
        assert_eq!(arguments, args(&["-acodec", "aac", "-c:v", "copy"]));
    }

    #[test]
    fn dictionary_updates_use_the_effective_value_and_preserve_other_keys() {
        let mut arguments = args(&[
            "-svtav1-params",
            "tune=0",
            "-svtav1-params",
            "tune=1:film-grain=8",
        ]);
        set_dictionary_value(&mut arguments, "-svtav1-params", "tune", Some("2"));
        assert_eq!(
            values(&arguments, "-svtav1-params"),
            vec!["film-grain=8:tune=2"]
        );
    }
}
