use deunicode::deunicode_with_tofu;
use rusqlite::{Connection, ToSql};
use unicode_general_category::{GeneralCategory, get_general_category};

use crate::{Result, text::normalize};

/// SQLite compares these as BLOBs, including the bucket byte and the NUL separator.
pub(crate) fn sort_key(display: Option<&str>, tag: Option<&str>, artist: bool) -> Option<Vec<u8>> {
    let display = display?.trim();
    if display.is_empty() {
        return None;
    }
    let source = tag.filter(|tag| !tag.trim().is_empty()).unwrap_or(display);
    let mut text = source.trim_start_matches(leading_symbol);
    if artist
        && text
            .get(..4)
            .is_some_and(|article| article.eq_ignore_ascii_case("the "))
        && !text[4..].trim().is_empty()
    {
        text = text[4..].trim_start_matches(leading_symbol);
    }
    let ascii = deunicode_with_tofu(text, "").trim().to_ascii_lowercase();
    let bucket = match ascii.as_bytes().first() {
        Some(letter @ b'a'..=b'z') => letter - b'a' + 1,
        _ => 0,
    };
    let mut key = Vec::with_capacity(ascii.len() + source.len() + 2);
    key.push(bucket);
    key.extend(ascii.bytes());
    key.push(0);
    key.extend(normalize(source).bytes());
    Some(key)
}

fn leading_symbol(c: char) -> bool {
    use GeneralCategory::*;
    c.is_whitespace()
        || matches!(
            get_general_category(c),
            ConnectorPunctuation
                | DashPunctuation
                | ClosePunctuation
                | FinalPunctuation
                | InitialPunctuation
                | OtherPunctuation
                | OpenPunctuation
                | CurrencySymbol
                | ModifierSymbol
                | MathSymbol
                | OtherSymbol
                | LineSeparator
                | ParagraphSeparator
                | SpaceSeparator
        )
}

pub(crate) fn index_key(blob: Option<&[u8]>) -> Option<String> {
    let bucket = *blob?.first()?;
    match bucket {
        0 => Some("#".into()),
        1..=26 => Some(char::from(b'A' + bucket - 1).to_string()),
        _ => None,
    }
}

/// The source may include filters. All rows without keys trail the indexed rows, so
/// counting by bucket and accumulating in bucket order gives the list offsets.
pub(crate) fn sections(
    conn: &Connection,
    source: &str,
    key: &str,
    descending: bool,
    params: &[&dyn ToSql],
) -> Result<Vec<crate::Section>> {
    let direction = if descending { "DESC" } else { "ASC" };
    let sql = format!(
        "WITH buckets AS (
            SELECT substr({key}, 1, 1) AS bucket, COUNT(*) AS size FROM {source}
            GROUP BY bucket HAVING bucket IS NOT NULL
         )
         SELECT bucket, COALESCE(SUM(size) OVER (
            ORDER BY bucket {direction} ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING
         ), 0) FROM buckets ORDER BY bucket {direction}"
    );
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(params)?;
    let mut sections = Vec::new();
    while let Some(row) = rows.next()? {
        let bucket: Vec<u8> = row.get(0)?;
        if let Some(key) = index_key(Some(&bucket)) {
            sections.push(crate::Section {
                key,
                offset: row.get::<_, i64>(1)? as u64,
            });
        }
    }
    Ok(sections)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_transliterations_and_buckets() {
        for (text, tag, artist, bucket, ascii) in [
            ("中華", None, false, "Z", "zhong hua"),
            ("曾经", None, false, "C", "ceng jing"),
            ("かな", None, false, "K", "kana"),
            ("東京", None, false, "D", "dong jing"),
            ("東京", Some("とうきょう"), false, "T", "toukiyou"),
            ("한국", None, false, "H", "hangug"),
            ("Москва", None, false, "M", "moskva"),
            ("Αθήνα", None, false, "A", "athena"),
            ("　「…★Alpha」", None, false, "A", "alpha]"),
            ("#１２", None, false, "#", "12"),
            ("…★★", None, false, "#", ""),
            ("「tHe Beatles", None, true, "B", "beatles"),
            ("The Beatles", None, false, "T", "the beatles"),
            ("The", None, true, "T", "the"),
            ("A Mei", None, true, "A", "a mei"),
            ("An Wen", None, true, "A", "an wen"),
        ] {
            let key = sort_key(Some(text), tag, artist).unwrap();
            assert_eq!(index_key(Some(&key)).as_deref(), Some(bucket), "{text}");
            assert_eq!(
                key[1..].split(|b| *b == 0).next().unwrap(),
                ascii.as_bytes(),
                "{text}"
            );
            assert!(
                key.ends_with(normalize(tag.unwrap_or(text)).as_bytes()),
                "{text}"
            );
        }
        assert_eq!(sort_key(None, Some("A tag"), false), None);
        assert_eq!(sort_key(Some(""), None, false), None);
    }
}
