// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Numbers as text that sorts the way the numbers do.
//!
//! Log attributes are stored as the exact text the sender wrote. PostgreSQL
//! compares them as arbitrary-precision `numeric` (`temps_log_numeric`).
//! ClickHouse has no such type, and a `Float64` cannot tell 9007199254740993
//! from its neighbour, so a number is turned into a key instead:
//!
//! - zero: `1`
//! - positive: `2`, the decimal exponent (offset, seven digits), the digits
//!   without leading or trailing zeros
//! - negative: `0`, the exponent and the digits with every digit `d` replaced
//!   by `9 - d`, then `~`, which sorts after every digit
//!
//! Two keys compare, byte by byte, as their numbers do, and are equal exactly
//! when the numbers are (`1.0` and `1`). [`sort_key`] builds the key in Rust
//! and [`sort_key_sql`] in ClickHouse; a test runs both, and
//! `temps_log_numeric`, over the same values.

/// Longest text read as a number, the limit of `temps_log_numeric`.
const MAX_NUMBER_BYTES: usize = 16_384;

/// Added to exponents so that they are seven-digit and never negative.
const EXPONENT_OFFSET: i64 = 5_000_000;

/// What a PostgreSQL `numeric` holds: this many digits before the decimal
/// point and after it. A number outside is an error there, which
/// `temps_log_numeric` turns into NULL.
const MAX_INTEGER_DIGITS: i64 = 131_072;
const MAX_FRACTION_DIGITS: i64 = 16_383;

/// The largest exponent PostgreSQL reads, whatever it is applied to: a zero
/// may carry one far outside the limits above.
const MAX_EXPONENT: i64 = 1_073_741_823;

/// The digits of [`MAX_EXPONENT`].
const MAX_EXPONENT_DIGITS: usize = 10;

/// The sort key of `text`, or `None` when it is not a plain decimal number
/// (optional sign, digits with an optional point, optional exponent) that a
/// PostgreSQL `numeric` can hold.
pub(crate) fn sort_key(text: &str) -> Option<String> {
    if text.len() > MAX_NUMBER_BYTES {
        return None;
    }
    let (negative, unsigned) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(at) => (&unsigned[..at], parse_exponent(&unsigned[at + 1..])?),
        None => (unsigned, 0),
    };
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let all_digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if (integer.is_empty() && fraction.is_empty()) || !all_digits(integer) || !all_digits(fraction)
    {
        return None;
    }

    if fraction.len() as i64 - exponent > MAX_FRACTION_DIGITS {
        return None;
    }

    let digits = format!("{integer}{fraction}");
    let significant = digits.trim_start_matches('0');
    let leading_zeros = digits.len() - significant.len();
    let significant = significant.trim_end_matches('0');
    if significant.is_empty() {
        return Some("1".to_string());
    }
    // The value is 0.<significant> * 10^exponent.
    let exponent = integer.len() as i64 - leading_zeros as i64 + exponent;
    if exponent > MAX_INTEGER_DIGITS {
        return None;
    }
    if negative {
        let complement: String = significant
            .bytes()
            .map(|digit| char::from(b'0' + b'9' - digit))
            .collect();
        Some(format!("0{:07}{complement}~", EXPONENT_OFFSET - exponent))
    } else {
        Some(format!("2{:07}{significant}", EXPONENT_OFFSET + exponent))
    }
}

fn parse_exponent(text: &str) -> Option<i64> {
    let (negative, digits) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let digits = digits.trim_start_matches('0');
    let size = if digits.is_empty() {
        0
    } else if digits.len() > MAX_EXPONENT_DIGITS {
        return None;
    } else {
        digits
            .parse()
            .ok()
            .filter(|size: &i64| *size <= MAX_EXPONENT)?
    };
    Some(if negative { -size } else { size })
}

/// ClickHouse SQL for [`sort_key`] of the string expression `text`:
/// `Nullable(String)`, NULL when it is not a number.
///
/// `arrayMap` over a one-element array is how a value is named once and used
/// several times; `text` appears in the result exactly once, so an expression
/// holding a bind placeholder keeps one placeholder. The patterns avoid the
/// question mark, which the client reads as a placeholder.
pub(crate) fn sort_key_sql(text: &str) -> String {
    // v: the text. m: mantissa digits and point. e: the exponent. p: the
    // position of the point, 0 without one. d: all mantissa digits. s: d
    // without leading zeros. n: s without trailing zeros. x: the decimal
    // exponent of 0.n.
    let offset = EXPONENT_OFFSET;
    let exponent = format!("[eE][+-]{{0,1}}0*[0-9]{{1,{MAX_EXPONENT_DIGITS}}}");
    format!(
        "arrayMap(v -> if(length(v) <= {MAX_NUMBER_BYTES} AND match(v, \
         '^[+-]{{0,1}}([0-9]+([.][0-9]*){{0,1}}|[.][0-9]+)({exponent}){{0,1}}$'), \
         arrayMap((m, e) -> \
         arrayMap((p, d) -> \
         arrayMap(s -> \
         arrayMap((n, x) -> multiIf(abs(e) > {MAX_EXPONENT}, NULL, \
         if(p = 0, 0, toInt64(length(m)) - p) - e > {MAX_FRACTION_DIGITS}, NULL, \
         n = '', '1', \
         x > {MAX_INTEGER_DIGITS}, NULL, \
         startsWith(v, '-'), concat('0', toString({offset} - x), \
         translate(n, '0123456789', '9876543210'), '~'), \
         concat('2', toString({offset} + x), n)), \
         [replaceRegexpOne(s, '0+$', '')], \
         [if(p = 0, toInt64(length(m)), p - 1) - toInt64(length(d) - length(s)) + e])[1], \
         [replaceRegexpOne(d, '^0+', '')])[1], \
         [toInt64(position(m, '.'))], [replaceAll(m, '.', '')])[1], \
         [extract(v, '^[+-]{{0,1}}([0-9.]+)')], \
         [if(match(v, '[eE]-'), -1, 1) \
         * toInt64OrZero(replaceRegexpOne(extract(v, '[eE][+-]{{0,1}}([0-9]+)$'), '^0+', ''))])[1], \
         NULL), [{text}])[1]"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_sort_as_the_numbers_do() {
        let ascending = [
            "-1e400",
            "-9007199254740993",
            "-9007199254740992",
            "-12",
            "-1.23",
            "-1.2",
            "-0.5",
            "-1e-30",
            "0",
            "1e-30",
            "0.05",
            "0.5",
            "1.2",
            "1.23",
            "9.99",
            "10",
            "12",
            "9007199254740992",
            "9007199254740993",
            "1790000000.123456788",
            "1790000000.123456789",
        ];
        let keys: Vec<String> = ascending
            .iter()
            .map(|text| sort_key(text).unwrap_or_else(|| panic!("{text} is a number")))
            .collect();
        let mut by_key: Vec<(&String, &str)> = keys.iter().zip(ascending).collect();
        by_key.sort();
        // 1790000000.x sorts between 12 and 9007199254740992.
        let sorted: Vec<&str> = by_key.into_iter().map(|(_, text)| text).collect();
        let mut expected = ascending.to_vec();
        let billions = expected.split_off(ascending.len() - 2);
        let at = expected.iter().position(|text| *text == "12").unwrap() + 1;
        expected.splice(at..at, billions);
        assert_eq!(sorted, expected);
    }

    #[test]
    fn spellings_of_one_number_share_a_key() {
        for spellings in [
            &["1", "+1", "01", "1.", "1.0", "1e0", "10e-1", ".1E+1"][..],
            &["0", "-0", "0.000", "0e99"],
            &["-120", "-1.2e2", "-1200E-1"],
        ] {
            let keys: std::collections::BTreeSet<_> =
                spellings.iter().map(|text| sort_key(text)).collect();
            assert_eq!(keys.len(), 1, "{spellings:?}: {keys:?}");
            assert!(keys.iter().all(Option::is_some));
        }
    }

    #[test]
    fn text_that_is_not_a_decimal_number_has_no_key() {
        for text in [
            "", "+", "-", ".", "e5", "1e", "1e+", "1.2.3", " 1", "1 ", "0x10", "NaN", "inf", "1_0",
            "١",
        ] {
            assert_eq!(sort_key(text), None, "{text:?}");
        }
        assert!(sort_key(&"9".repeat(MAX_NUMBER_BYTES)).is_some());
        assert_eq!(sort_key(&"9".repeat(MAX_NUMBER_BYTES + 1)), None);
    }

    #[test]
    fn numbers_postgres_cannot_hold_have_no_key() {
        for (held, not_held) in [
            ("1e131071", "1e131072"),
            ("0.01e131073", "0.01e131074"),
            ("1e-16383", "1e-16384"),
            ("1.5e-16382", "1.5e-16383"),
            ("0e999999999", "0e-16384"),
            ("0e1073741823", "0e1073741824"),
        ] {
            assert!(sort_key(held).is_some(), "{held}");
            assert_eq!(sort_key(not_held), None, "{not_held}");
        }
        assert_eq!(sort_key("1e99999999999999999999"), None);
        assert_eq!(sort_key("1e-99999999999999999999"), None);
        assert_eq!(sort_key("1e00000000000000000002"), sort_key("100"));
    }

    #[test]
    fn the_sql_names_its_argument_once_and_has_no_stray_placeholder() {
        let sql = sort_key_sql("attributes[?]");
        assert_eq!(sql.matches('?').count(), 1);
    }
}
