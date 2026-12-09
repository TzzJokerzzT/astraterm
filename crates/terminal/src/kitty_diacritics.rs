//! The row/column diacritics a kitty Unicode placeholder encodes a number with.
//!
//! Upstream: <https://sw.kovidgoyal.net/kitty/graphics-protocol/>, section "Unicode
//! placeholders". A placeholder cell carries up to three combining characters after
//! `U+10EEEE` — row, column and the most significant byte of the image id — and each
//! one encodes a number *by its index in this table*: index 0 is `U+0305`, index 1 is
//! `U+030D`, and so on.
//!
//! The table is vendored verbatim, in file order, from
//! `odd/reference/kitty-rowcolumn-diacritics.txt`. That file states the rule it was
//! built with: combining characters of Unicode general category `Mn`, combining class
//! 230 (above the base character, so they stack instead of displacing it) and with no
//! decomposition mapping, taken from `UnicodeData.txt` for Unicode 6.0.0, with the
//! accents that normalization fuses into a precomposed letter (`0300`-`0304` and the
//! rest of the list its header names) removed — a fused diacritic would change the
//! text it is meant to describe.
//!
//! The order *is* the protocol, so this table must never be sorted, deduplicated or
//! regenerated from a newer Unicode: doing so renumbers every cell of every image a
//! client draws with placeholders.

/// The diacritics kitty numbers placeholder rows and columns with, in protocol order.
///
/// Index in this array is the value the diacritic encodes. It is exactly the first
/// field of every entry of the vendored file, in order, so it can be checked against
/// that file mechanically instead of by eye.
pub const ROW_COLUMN_DIACRITICS: [char; 297] = [
    '\u{0305}',
    '\u{030D}',
    '\u{030E}',
    '\u{0310}',
    '\u{0312}',
    '\u{033D}',
    '\u{033E}',
    '\u{033F}',
    '\u{0346}',
    '\u{034A}',
    '\u{034B}',
    '\u{034C}',
    '\u{0350}',
    '\u{0351}',
    '\u{0352}',
    '\u{0357}',
    '\u{035B}',
    '\u{0363}',
    '\u{0364}',
    '\u{0365}',
    '\u{0366}',
    '\u{0367}',
    '\u{0368}',
    '\u{0369}',
    '\u{036A}',
    '\u{036B}',
    '\u{036C}',
    '\u{036D}',
    '\u{036E}',
    '\u{036F}',
    '\u{0483}',
    '\u{0484}',
    '\u{0485}',
    '\u{0486}',
    '\u{0487}',
    '\u{0592}',
    '\u{0593}',
    '\u{0594}',
    '\u{0595}',
    '\u{0597}',
    '\u{0598}',
    '\u{0599}',
    '\u{059C}',
    '\u{059D}',
    '\u{059E}',
    '\u{059F}',
    '\u{05A0}',
    '\u{05A1}',
    '\u{05A8}',
    '\u{05A9}',
    '\u{05AB}',
    '\u{05AC}',
    '\u{05AF}',
    '\u{05C4}',
    '\u{0610}',
    '\u{0611}',
    '\u{0612}',
    '\u{0613}',
    '\u{0614}',
    '\u{0615}',
    '\u{0616}',
    '\u{0617}',
    '\u{0657}',
    '\u{0658}',
    '\u{0659}',
    '\u{065A}',
    '\u{065B}',
    '\u{065D}',
    '\u{065E}',
    '\u{06D6}',
    '\u{06D7}',
    '\u{06D8}',
    '\u{06D9}',
    '\u{06DA}',
    '\u{06DB}',
    '\u{06DC}',
    '\u{06DF}',
    '\u{06E0}',
    '\u{06E1}',
    '\u{06E2}',
    '\u{06E4}',
    '\u{06E7}',
    '\u{06E8}',
    '\u{06EB}',
    '\u{06EC}',
    '\u{0730}',
    '\u{0732}',
    '\u{0733}',
    '\u{0735}',
    '\u{0736}',
    '\u{073A}',
    '\u{073D}',
    '\u{073F}',
    '\u{0740}',
    '\u{0741}',
    '\u{0743}',
    '\u{0745}',
    '\u{0747}',
    '\u{0749}',
    '\u{074A}',
    '\u{07EB}',
    '\u{07EC}',
    '\u{07ED}',
    '\u{07EE}',
    '\u{07EF}',
    '\u{07F0}',
    '\u{07F1}',
    '\u{07F3}',
    '\u{0816}',
    '\u{0817}',
    '\u{0818}',
    '\u{0819}',
    '\u{081B}',
    '\u{081C}',
    '\u{081D}',
    '\u{081E}',
    '\u{081F}',
    '\u{0820}',
    '\u{0821}',
    '\u{0822}',
    '\u{0823}',
    '\u{0825}',
    '\u{0826}',
    '\u{0827}',
    '\u{0829}',
    '\u{082A}',
    '\u{082B}',
    '\u{082C}',
    '\u{082D}',
    '\u{0951}',
    '\u{0953}',
    '\u{0954}',
    '\u{0F82}',
    '\u{0F83}',
    '\u{0F86}',
    '\u{0F87}',
    '\u{135D}',
    '\u{135E}',
    '\u{135F}',
    '\u{17DD}',
    '\u{193A}',
    '\u{1A17}',
    '\u{1A75}',
    '\u{1A76}',
    '\u{1A77}',
    '\u{1A78}',
    '\u{1A79}',
    '\u{1A7A}',
    '\u{1A7B}',
    '\u{1A7C}',
    '\u{1B6B}',
    '\u{1B6D}',
    '\u{1B6E}',
    '\u{1B6F}',
    '\u{1B70}',
    '\u{1B71}',
    '\u{1B72}',
    '\u{1B73}',
    '\u{1CD0}',
    '\u{1CD1}',
    '\u{1CD2}',
    '\u{1CDA}',
    '\u{1CDB}',
    '\u{1CE0}',
    '\u{1DC0}',
    '\u{1DC1}',
    '\u{1DC3}',
    '\u{1DC4}',
    '\u{1DC5}',
    '\u{1DC6}',
    '\u{1DC7}',
    '\u{1DC8}',
    '\u{1DC9}',
    '\u{1DCB}',
    '\u{1DCC}',
    '\u{1DD1}',
    '\u{1DD2}',
    '\u{1DD3}',
    '\u{1DD4}',
    '\u{1DD5}',
    '\u{1DD6}',
    '\u{1DD7}',
    '\u{1DD8}',
    '\u{1DD9}',
    '\u{1DDA}',
    '\u{1DDB}',
    '\u{1DDC}',
    '\u{1DDD}',
    '\u{1DDE}',
    '\u{1DDF}',
    '\u{1DE0}',
    '\u{1DE1}',
    '\u{1DE2}',
    '\u{1DE3}',
    '\u{1DE4}',
    '\u{1DE5}',
    '\u{1DE6}',
    '\u{1DFE}',
    '\u{20D0}',
    '\u{20D1}',
    '\u{20D4}',
    '\u{20D5}',
    '\u{20D6}',
    '\u{20D7}',
    '\u{20DB}',
    '\u{20DC}',
    '\u{20E1}',
    '\u{20E7}',
    '\u{20E9}',
    '\u{20F0}',
    '\u{2CEF}',
    '\u{2CF0}',
    '\u{2CF1}',
    '\u{2DE0}',
    '\u{2DE1}',
    '\u{2DE2}',
    '\u{2DE3}',
    '\u{2DE4}',
    '\u{2DE5}',
    '\u{2DE6}',
    '\u{2DE7}',
    '\u{2DE8}',
    '\u{2DE9}',
    '\u{2DEA}',
    '\u{2DEB}',
    '\u{2DEC}',
    '\u{2DED}',
    '\u{2DEE}',
    '\u{2DEF}',
    '\u{2DF0}',
    '\u{2DF1}',
    '\u{2DF2}',
    '\u{2DF3}',
    '\u{2DF4}',
    '\u{2DF5}',
    '\u{2DF6}',
    '\u{2DF7}',
    '\u{2DF8}',
    '\u{2DF9}',
    '\u{2DFA}',
    '\u{2DFB}',
    '\u{2DFC}',
    '\u{2DFD}',
    '\u{2DFE}',
    '\u{2DFF}',
    '\u{A66F}',
    '\u{A67C}',
    '\u{A67D}',
    '\u{A6F0}',
    '\u{A6F1}',
    '\u{A8E0}',
    '\u{A8E1}',
    '\u{A8E2}',
    '\u{A8E3}',
    '\u{A8E4}',
    '\u{A8E5}',
    '\u{A8E6}',
    '\u{A8E7}',
    '\u{A8E8}',
    '\u{A8E9}',
    '\u{A8EA}',
    '\u{A8EB}',
    '\u{A8EC}',
    '\u{A8ED}',
    '\u{A8EE}',
    '\u{A8EF}',
    '\u{A8F0}',
    '\u{A8F1}',
    '\u{AAB0}',
    '\u{AAB2}',
    '\u{AAB3}',
    '\u{AAB7}',
    '\u{AAB8}',
    '\u{AABE}',
    '\u{AABF}',
    '\u{AAC1}',
    '\u{FE20}',
    '\u{FE21}',
    '\u{FE22}',
    '\u{FE23}',
    '\u{FE24}',
    '\u{FE25}',
    '\u{FE26}',
    '\u{10A0F}',
    '\u{10A38}',
    '\u{1D185}',
    '\u{1D186}',
    '\u{1D187}',
    '\u{1D188}',
    '\u{1D189}',
    '\u{1D1AA}',
    '\u{1D1AB}',
    '\u{1D1AC}',
    '\u{1D1AD}',
    '\u{1D242}',
    '\u{1D243}',
    '\u{1D244}',
];

/// The diacritic that encodes `index`, or `None` when the table has no such entry.
///
/// A number a client sends past the end of the table is not a diacritic this terminal
/// knows, which is why the answer is an `Option` and not a fallback character: a
/// fallback would silently draw the wrong slice of the image (S6).
pub fn diacritic_at(index: usize) -> Option<char> {
    ROW_COLUMN_DIACRITICS.get(index).copied()
}

/// The number `diacritic` encodes, or `None` when it is not in the table.
///
/// The scan is linear and assumes nothing about the order, because the order is the
/// protocol's and not sortedness: a binary search would silently start answering
/// `None` if a re-derivation of the table stopped being ascending. 297 comparisons per
/// diacritic is nothing next to shaping the cell the diacritic describes.
pub fn index_of(diacritic: char) -> Option<usize> {
    ROW_COLUMN_DIACRITICS
        .iter()
        .position(|&entry| entry == diacritic)
}

#[cfg(test)]
mod tests {
    use super::{ROW_COLUMN_DIACRITICS, diacritic_at, index_of};

    // The three entries the protocol itself spells out, in the order it numbers them.
    #[test]
    fn the_table_starts_with_the_three_entries_the_protocol_names() {
        assert_eq!(diacritic_at(0), Some('\u{0305}'));
        assert_eq!(diacritic_at(1), Some('\u{030D}'));
        assert_eq!(diacritic_at(2), Some('\u{030E}'));
    }

    // The table has to end where the vendored file ends: a truncated copy would refuse
    // the highest rows of a large image, and a padded one would answer with a
    // character that encodes nothing.
    #[test]
    fn the_table_ends_at_the_last_vendored_entry() {
        assert_eq!(ROW_COLUMN_DIACRITICS.len(), 297);
        assert_eq!(diacritic_at(296), Some('\u{1D244}'));
    }

    // An index one past the end is out of range, and so is any larger one.
    #[test]
    fn an_index_past_the_end_encodes_no_diacritic() {
        assert_eq!(diacritic_at(297), None);
        assert_eq!(diacritic_at(usize::MAX), None);
    }

    // A character that is not in the table encodes no number: an ordinary letter, and
    // `U+0300`, the combining grave the vendored file deliberately leaves out because
    // normalization fuses it into `À`.
    #[test]
    fn a_character_outside_the_table_encodes_no_number() {
        assert_eq!(index_of('a'), None);
        assert_eq!(index_of('\u{0300}'), None);
    }

    // The table is the protocol's numbering, so it has to be the vendored file's
    // sequence entry for entry: a swapped or mistyped middle entry would still
    // round-trip against itself while renumbering every placeholder cell it encodes.
    #[test]
    fn the_table_is_the_vendored_reference_sequence() {
        const REFERENCE: &str =
            include_str!("../../../odd/reference/kitty-rowcolumn-diacritics.txt");
        let expected: Vec<char> = REFERENCE
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| {
                let code = line.split(';').next().unwrap_or(line);
                let value = u32::from_str_radix(code, 16).expect("a hex codepoint");
                char::from_u32(value).expect("a codepoint Unicode 6.0.0 defines")
            })
            .collect();
        assert_eq!(expected.len(), 297, "the reference is the whole table");
        assert_eq!(ROW_COLUMN_DIACRITICS.as_slice(), expected.as_slice());
    }

    // Every entry answers with its own index, which is what makes one copy of the data
    // serve both directions.
    #[test]
    fn every_entry_round_trips_to_its_own_index() {
        for (index, diacritic) in ROW_COLUMN_DIACRITICS.iter().enumerate() {
            assert_eq!(index_of(*diacritic), Some(index), "entry {index}");
            assert_eq!(diacritic_at(index), Some(*diacritic), "entry {index}");
        }
    }
}
