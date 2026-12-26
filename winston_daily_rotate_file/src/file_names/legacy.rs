//! File names that only releases before 0.5 wrote.
//!
//! They differ from the current names in two ways:
//!
//! - In a date with dots the number of a file comes before the last one, as in
//!   `app.log.2026.01_1.31`.
//! - An archive whose name was taken has a second number at its end, as in
//!   `app.log.2026-01-31_1.gz`.
//!
//! Nothing generates these forms any more. They are recognised only so that
//! retention and shipping still clean up the files of those releases. Deleting
//! this module and its call in [`FileNames::parse`] drops the support.

use chrono::NaiveDateTime;

use super::{parse_index, FileNames};

/// Read the part of a name after its base as one of the old forms. `number` is
/// the one ahead of the date, and `text` the rest without `.gz`.
///
/// The second value orders the files of one date. Compressing a file freed its
/// first number. Those releases went back and forth between two of them, and the
/// second number went up after each pair.
pub(super) fn parse(
    names: &FileNames,
    number: Option<u64>,
    text: &str,
    compressed: bool,
) -> Option<(NaiveDateTime, u64)> {
    if let Some(found) = number_inside_date(names, number, text) {
        return Some(found);
    }
    let (text, archive) = text.rsplit_once('_').filter(|_| compressed)?;
    let (date, index) = names
        .parse_date(text)
        .map(|date| (date, number.unwrap_or(0)))
        .or_else(|| number_inside_date(names, number, text))?;
    let earlier = parse_index(archive)?.saturating_mul(2);
    Some((date, earlier.saturating_add(index)))
}

/// `2026.01_1.31`. A name has a number ahead of the date or inside it, not both.
fn number_inside_date(
    names: &FileNames,
    number: Option<u64>,
    text: &str,
) -> Option<(NaiveDateTime, u64)> {
    if number.is_some() {
        return None;
    }
    let (head, last_part) = text.rsplit_once('.')?;
    let (head, number) = head.rsplit_once('_')?;
    let date = names.parse_date(&format!("{head}.{last_part}"))?;
    Some((date, parse_index(number)?))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use chrono::{TimeZone, Utc};

    use crate::file_names::tests::{names, PATTERNS};

    /// How the releases before 0.5 named files, for one directory in memory.
    mod earlier_release {
        use super::BTreeSet;
        use std::path::Path;

        fn split(name: &str) -> (&str, &str) {
            let path = Path::new(name);
            (
                path.file_stem().unwrap().to_str().unwrap(),
                path.extension().and_then(|e| e.to_str()).unwrap_or(""),
            )
        }

        fn first_free(files: &BTreeSet<String>, name: impl Fn(u32) -> String) -> String {
            (0..).map(name).find(|n| !files.contains(n)).unwrap()
        }

        pub fn create(files: &mut BTreeSet<String>, dated: &str) -> String {
            let (stem, ext) = split(dated);
            let name = first_free(files, |counter| match counter {
                0 => dated.to_owned(),
                _ if ext.is_empty() => format!("{stem}_{counter}"),
                _ => format!("{stem}_{counter}.{ext}"),
            });
            files.insert(name.clone());
            name
        }

        pub fn compress(files: &mut BTreeSet<String>, file: &str) -> String {
            let (stem, ext) = split(file);
            let name = first_free(files, |counter| match (counter, ext.is_empty()) {
                (0, true) => format!("{stem}.gz"),
                (0, false) => format!("{stem}.{ext}.gz"),
                (_, true) => format!("{stem}_{counter}.gz"),
                (_, false) => format!("{stem}.{ext}_{counter}.gz"),
            });
            files.remove(file);
            files.insert(name.clone());
            name
        }
    }

    /// `left_over` files are plain ones of earlier runs, which no later run
    /// compressed.
    fn names_of_an_earlier_release(dated: &str, compressed: bool, left_over: u32) -> Vec<String> {
        let mut files = BTreeSet::new();
        let mut made: Vec<_> = (0..left_over)
            .map(|_| earlier_release::create(&mut files, dated))
            .collect();
        let mut active = earlier_release::create(&mut files, dated);
        for _ in 0..21 {
            let next = earlier_release::create(&mut files, dated);
            made.push(match compressed {
                true => earlier_release::compress(&mut files, &active),
                false => active,
            });
            active = next;
        }
        made
    }

    #[test]
    fn names_of_earlier_releases_are_recognised_in_the_order_they_were_made() {
        for (base, pattern, compressed, left_over) in ["app.log", "app", "my_app.v2.log"]
            .into_iter()
            .flat_map(|base| PATTERNS.map(|pattern| (base, pattern)))
            .flat_map(|(b, p)| {
                [
                    (b, p, false, 0),
                    (b, p, true, 0),
                    (b, p, true, 1),
                    (b, p, true, 3),
                ]
            })
        {
            let names = names(base, pattern);
            // The second hour has two digits, like a counter.
            for hour in [8, 23] {
                let now = Utc.with_ymd_and_hms(2026, 12, 25, hour, 0, 0).unwrap();
                let date = names.date(&now);
                let mut made =
                    names_of_an_earlier_release(&names.name(&date, 0), compressed, left_over);
                let parse = |name: &str| {
                    let parsed = names.parse(name);
                    parsed.unwrap_or_else(|| panic!("{pattern}: {name} is not recognised"))
                };
                // The first file after an upgrade is the newest.
                made.push(names.name(&date, parse(&made[made.len() - 1]).index + 1));

                for pair in made.windows(2) {
                    assert_eq!(parse(&pair[0]).date, parse(&pair[1]).date);
                    assert!(parse(&pair[0]) < parse(&pair[1]), "{pattern}: {pair:?}");
                }
            }
        }
    }
}
