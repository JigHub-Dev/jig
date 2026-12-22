//! When two names are the same name on some disk. Two keys: [`name_key`] (what a disk that folds
//! names takes for one: collisions) and [`zone_key`] (that, without invisible code points: what a
//! protection must not be dodged with).

use unicode_normalization::UnicodeNormalization;

/// Code points some filesystem leaves out when it compares names (HFS+) or nobody sees.
fn is_ignorable(c: char) -> bool {
    matches!(
        u32::from(c),
        0x00AD
            | 0x034F
            | 0x061C
            | 0x115F
            | 0x1160
            | 0x17B4
            | 0x17B5
            | 0x180B..=0x180F
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0x3164
            | 0xFE00..=0xFE0F
            | 0xFEFF
            | 0xFFA0
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xFFF0..=0xFFF8
            | 0xE0000..=0xE0FFF
    )
}

fn full_fold(s: &str) -> String {
    caseless::default_case_fold_str(s)
}

/// The key of a name or a `/`-separated path: two that a disk may take for the same one have the
/// same key. NFD, Unicode full case folding (`ß` is `ss`), then the simple upper and lower
/// mappings (the dotless `ı` is `i`, as for NTFS), in NFC. No code point is left out: APFS and
/// ext4 keep `❤` and `❤️` as two files. For comparing only: it is never the name that gets written.
pub fn name_key(name: &str) -> String {
    if name.is_ascii() {
        return name.to_ascii_lowercase();
    }
    let plain: String = name.nfd().collect();
    let cased = full_fold(&plain).to_uppercase().to_lowercase();
    // Folding again undoes what lowering adds by context (the final sigma).
    full_fold(&cased).nfd().nfc().collect()
}

/// [`name_key`] without invisible code points: for protected, zone and reserved names, which HFS+
/// (it does leave them out) or a reader's eye must not tell apart.
pub fn zone_key(name: &str) -> String {
    if name.is_ascii() {
        return name.to_ascii_lowercase();
    }
    let seen: String = name.nfd().filter(|c| !is_ignorable(*c)).collect();
    name_key(&seen)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_a_disk_may_take_for_one_share_a_key() {
        for (a, b) in [
            ("stra\u{df}e", "STRASSE"),
            ("stra\u{1e9e}e", "strasse"),
            ("\u{1e9e}", "\u{df}"),
            ("\u{17f}", "s"),
            ("\u{e9}", "e\u{301}"),
            ("\u{c9}", "e\u{301}"),
            ("\u{212a}", "k"),
            ("\u{2126}", "\u{3c9}"),
            ("\u{131}", "i"),
            ("\u{130}", "i\u{307}"),
            ("\u{3a3}\u{3a3}", "\u{3c3}\u{3c2}"),
            ("\u{fb01}n", "FIN"),
            ("\u{1fb3}", "\u{3b1}\u{3b9}"),
            ("Dir/Stra\u{1e9e}e", "dir/strasse"),
        ] {
            assert_eq!(name_key(a), name_key(b), "{a:?} {b:?}");
        }
    }

    #[test]
    fn different_names_keep_different_keys() {
        for (a, b) in [("a", "b"), ("e", "\u{e9}"), ("ss", "s"), ("a/b", "ab")] {
            assert_ne!(name_key(a), name_key(b), "{a:?} {b:?}");
        }
    }

    #[test]
    fn invisible_code_points_count_for_zones_and_not_for_collisions() {
        for (a, b) in [
            ("a\u{200c}b", "ab"),
            ("\u{2764}\u{fe0f}", "\u{2764}"),
            ("co\u{ad}op", "coop"),
            ("fu\u{200b}\u{df}", "fuss"),
            ("a\u{1bca0}\u{fff0}b", "ab"),
        ] {
            assert_ne!(name_key(a), name_key(b), "{a:?} {b:?}");
            assert_eq!(zone_key(a), zone_key(b), "{a:?} {b:?}");
        }
        assert_eq!(name_key("Ma\u{df}e"), name_key("Masse"));
    }

    /// Every character that folding or normalization changes, against its spellings.
    #[test]
    fn every_spelling_of_every_character_has_one_key() {
        for c in (0..=0x10FFFF_u32).filter_map(char::from_u32) {
            let s = c.to_string();
            let key = name_key(&s);
            assert_eq!(name_key(&key), key, "{c:?} is not stable");
            for v in [
                s.nfd().collect::<String>(),
                s.nfc().collect(),
                full_fold(&s),
                s.to_uppercase(),
                s.to_lowercase(),
            ] {
                assert_eq!(name_key(&v), key, "{c:?} {v:?}");
            }
        }
    }
}
