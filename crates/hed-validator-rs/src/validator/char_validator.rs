use crate::errors::codes;
use crate::schema::Schema;
use chrono::DateTime;
use regex::Regex;
use std::sync::LazyLock;

static NUMERIC_LITERAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[+-]?(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?$").expect("static numeric regex is valid")
});
/// ISO-8601 date-time, per hed-python's class_regex.json `dateTimeClass` word pattern.
static DATE_TIME_LITERAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})?$")
        .expect("static date-time regex is valid")
});

/// Returns the first character in `s` that is never allowed in a raw HED tag: control
/// characters (other than tab/newline/CR) and the curly-brace splice syntax (which is only
/// meaningful as a whole standalone `{col}` token, checked separately).
pub fn first_invalid_raw_char(s: &str) -> Option<char> {
    s.chars()
        .find(|c| c.is_control() && *c != '\n' && *c != '\r' && *c != '\t')
}

/// Whether `text` is a well-formed literal for the given schema value class.
///
/// `numericClass` and `dateTimeClass` are checked as a whole value. All other known classes
/// (nameClass, textClass, ...) are checked per-character against the schema's parsed
/// `allowed_characters` list.
pub fn is_valid_for_value_class(schema: &Schema, class_name: &str, text: &str) -> bool {
    if class_name.eq_ignore_ascii_case("numericClass") {
        return is_valid_numeric_literal(text);
    }
    if class_name.eq_ignore_ascii_case("dateTimeClass") {
        return is_valid_date_time(text);
    }
    match schema.value_classes.get(class_name) {
        Some(vc) => chars_allowed(text, &vc.allowed_characters),
        None => true,
    }
}

/// The code of the error for a value that its class doesn't allow. A number or a date is judged as
/// a whole, so no single character is to blame.
pub fn invalid_value_code(class_name: &str) -> &'static str {
    match class_name.to_lowercase().as_str() {
        "numericclass" | "datetimeclass" => codes::VALUE_INVALID,
        _ => codes::CHARACTER_INVALID,
    }
}

/// True if every character in `text` is licensed by the schema's `allowed_characters` list
/// for a value class (e.g. nameClass = letters/digits/underscore/hyphen; textClass = broad
/// printable-text).
fn chars_allowed(text: &str, allowed: &[String]) -> bool {
    let allows_letters = allowed.iter().any(|a| a == "letters");
    let allows_digits = allowed.iter().any(|a| a == "digits");
    let allows_blank = allowed.iter().any(|a| a == "blank");
    let allows_text = allowed.iter().any(|a| a == "text");

    text.chars().all(|c| {
        if allows_text {
            let cp = c as u32;
            let is_printable_ascii = (0x20..0x7F).contains(&cp)
                && c != ','
                && c != '['
                && c != ']'
                && c != '{'
                && c != '}';
            if is_printable_ascii || cp > 127 {
                return true;
            }
        }
        if allows_letters && c.is_alphabetic() {
            return true;
        }
        if allows_digits && c.is_ascii_digit() {
            return true;
        }
        if allows_blank && c == ' ' {
            return true;
        }
        allowed
            .iter()
            .any(|a| a.chars().count() == 1 && a.starts_with(c))
    })
}

/// Whether `text` is a date-time in HED's form, and that moment exists: no month 13, and no
/// 31 February.
fn is_valid_date_time(text: &str) -> bool {
    // RFC 3339 is this form with an offset at the end, which HED makes optional.
    DATE_TIME_LITERAL.is_match(text)
        && (DateTime::parse_from_rfc3339(text).is_ok()
            || DateTime::parse_from_rfc3339(&format!("{text}Z")).is_ok())
}

/// Strict numeric-literal grammar: an optional sign, an integer-or-decimal mantissa, and an
/// optional exponent. Nothing else is tolerated (no stray letters/symbols/units — those get
/// split off before this check runs).
pub fn is_valid_numeric_literal(s: &str) -> bool {
    NUMERIC_LITERAL.is_match(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case::without_an_offset("2023-02-28T10:00:00", true)]
    #[case::in_utc("2023-02-28T10:00:00Z", true)]
    #[case::with_an_offset("2023-02-28T10:00:00+05:30", true)]
    #[case::with_a_fraction("2023-02-28T10:00:00.123456", true)]
    #[case::on_a_leap_day("2024-02-29T10:00:00", true)]
    #[case::in_a_leap_second("2016-12-31T23:59:60Z", true)]
    #[case::on_31_february("2023-02-31T10:00:00", false)]
    #[case::on_31_february_with_an_offset("2023-02-31T10:00:00+05:30", false)]
    #[case::on_29_february_of_a_common_year("2023-02-29T10:00:00", false)]
    #[case::in_month_13("2023-13-01T10:00:00", false)]
    #[case::in_hour_25("2023-02-28T25:00:00", false)]
    #[case::with_an_offset_of_99_hours("2023-02-28T10:00:00+99:00", false)]
    #[case::with_a_space("2023-02-28 10:00:00", false)]
    #[case::in_lowercase("2023-02-28t10:00:00z", false)]
    #[case::in_arabic_digits("\u{662}\u{660}\u{662}\u{663}-02-28T10:00:00", false)]
    fn a_date_time_has_the_form_of_hed_and_exists(#[case] text: &str, #[case] expected: bool) {
        let valid = is_valid_date_time(text);

        assert_eq!(valid, expected);
    }
}
