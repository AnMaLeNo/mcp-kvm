//! Which keys give which character.
//!
//! A keyboard sends key positions, not characters: which character appears
//! depends on the layout chosen on the target, and on its system, since "French"
//! is not the same keyboard on a PC and on a Mac.
//!
//! A layout is written as its keyboard: one line per key, with the HID usage of
//! the key, then what it gives alone, with Shift, with AltGr (Option on a Mac),
//! and with both. `--` is nothing. `dead^` is an accent that waits for a letter:
//! followed by "e" it gives "ê", followed by a space it gives "^".
use std::collections::HashMap;

use kvm_protocol::command::Stroke;
use kvm_protocol::hid::mods::{RIGHT_ALT, SHIFT};

const SPACE: Stroke = Stroke::new(0, 0x2c);

const US: &str = r#"
35 ` ~
1E 1 !
1F 2 @
20 3 #
21 4 $
22 5 %
23 6 ^
24 7 &
25 8 *
26 9 (
27 0 )
2D - _
2E = +
14 q Q
1A w W
08 e E
15 r R
17 t T
1C y Y
18 u U
0C i I
12 o O
13 p P
2F [ {
30 ] }
31 \ |
04 a A
16 s S
07 d D
09 f F
0A g G
0B h H
0D j J
0E k K
0F l L
33 ; :
34 ' "
1D z Z
1B x X
06 c C
19 v V
05 b B
11 n N
10 m M
36 , <
37 . >
38 / ?
"#;

/// What Option adds to the US layout on a Mac.
const US_MAC: &str = r#"
35 -- -- dead` `
1E -- -- ¡ ⁄
1F -- -- ™ €
20 -- -- £ ‹
21 -- -- ¢ ›
22 -- -- ∞ ﬁ
23 -- -- § ﬂ
24 -- -- ¶ ‡
25 -- -- • °
26 -- -- ª ·
27 -- -- º ‚
2D -- -- – —
2E -- -- ≠ ±
14 -- -- œ Œ
1A -- -- ∑ „
08 -- -- dead´ ´
15 -- -- ® ‰
17 -- -- † ˇ
1C -- -- ¥ Á
18 -- -- dead¨ ¨
0C -- -- dead^ --
12 -- -- ø Ø
13 -- -- π ∏
2F -- -- “ ”
30 -- -- ‘ ’
31 -- -- « »
04 -- -- å Å
16 -- -- ß Í
07 -- -- ∂ Î
09 -- -- ƒ Ï
0A -- -- © --
0B -- -- -- Ó
0D -- -- ∆ Ô
0F -- -- ¬ Ò
33 -- -- … Ú
34 -- -- æ Æ
1D -- -- Ω ¸
1B -- -- ≈ --
06 -- -- ç Ç
19 -- -- √ ◊
05 -- -- ∫ ı
11 -- -- dead~ --
10 -- -- µ Â
36 -- -- ≤ ¯
37 -- -- ≥ --
38 -- -- ÷ ¿
"#;

/// The AZERTY of a PC: what Windows, Linux and the installers have in common.
const FR: &str = r#"
35 ²
1E & 1
1F é 2
20 " 3 #
21 ' 4 {
22 ( 5 [
23 - 6 |
24 è 7
25 _ 8 \
26 ç 9 ^
27 à 0 @
2D ) ° ]
2E = + }
14 a A
1A z Z
08 e E €
15 r R
17 t T
1C y Y
18 u U
0C i I
12 o O
13 p P
30 $ £ ¤
04 q Q
16 s S
07 d D
09 f F
0A g G
0B h H
0D j J
0E k K
0F l L
33 m M
34 ù %
31 * µ
64 < >
1D w W
1B x X
06 c C
19 v V
05 b B
11 n N
10 , ?
36 ; .
37 : /
38 ! §
"#;

const FR_WINDOWS: &str = r#"
1F -- -- dead~
24 -- -- dead`
2F dead^ dead¨
"#;

/// Linux gives ~ and ` at once, and has accents for the capitals behind AltGr.
const FR_LINUX: &str = r#"
1F -- -- ~
24 -- -- `
2F dead^ dead¨
10 -- -- dead´
31 -- -- dead`
1E -- -- ¹
14 -- -- æ Æ
1A -- -- «
1B -- -- »
37 -- -- ·
"#;

const FR_OTHER: &str = r#"
1F -- -- ~
24 -- -- `
"#;

/// The AZERTY of a Mac. The key left of W is left out on purpose: macOS swaps it
/// with the one left of 1 according to the kind of keyboard it believes it has.
/// Its @ and # are also behind Option on another key, which does not move; its <
/// and > are where macOS puts them for a keyboard it does not know.
const FR_MAC: &str = r#"
35 < > ≤ ≥
1E & 1 -- dead´
1F é 2 ë „
20 " 3 “ ”
21 ' 4 ‘ ’
22 ( 5 { [
23 § 6 ¶ å
24 è 7 « »
25 ! 8 ¡ Û
26 ç 9 Ç Á
27 à 0 ø Ø
2D ) ° } ]
2E - _ — –
14 a A æ Æ
1A z Z Â Å
08 e E ê Ê
15 r R ® ‚
17 t T † ™
1C y Y Ú Ÿ
18 u U º ª
0C i I î ï
12 o O œ Œ
13 p P π ∏
2F dead^ dead¨ ô Ô
30 $ * € ¥
31 dead` £ @ #
04 q Q ‡ Ω
16 s S Ò ∑
07 d D ∂ ∆
09 f F ƒ ·
0A g G ﬁ ﬂ
0B h H Ì Î
0D j J Ï Í
0E k K È Ë
0F l L ¬ |
33 m M µ Ó
34 ù % Ù ‰
1D w W ‹ ›
1B x X ≈ ⁄
06 c C © ¢
19 v V ◊ √
05 b B ß ∫
11 n N dead~ ı
10 , ? ∞ ¿
36 ; . … •
37 : / ÷ \
38 = + ≠ ±
"#;

/// The letters each accent goes on, each followed by what comes out.
const ACCENTS: [(char, &str); 5] = [
    ('^', "aâeêiîoôuûAÂEÊIÎOÔUÛ"),
    ('¨', "aäeëiïoöuüyÿAÄEËIÏOÖUÜYŸ"),
    ('`', "aàeèiìoòuùAÀEÈIÌOÒUÙ"),
    ('´', "aáeéiíoóuúAÁEÉIÍOÓUÚ"),
    ('~', "aãnñoõAÃNÑOÕ"),
];

/// The systems a target may run, as far as typing goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Flavour {
    Windows,
    Linux,
    Mac,
    Other,
}

/// The strokes that give each character: one, or an accent and its letter.
pub type Keys = HashMap<char, Vec<Stroke>>;

pub fn us(flavour: Flavour) -> Keys {
    build(&if flavour == Flavour::Mac { vec![US, US_MAC] } else { vec![US] }, flavour)
}

pub fn fr(flavour: Flavour) -> Keys {
    build(
        &match flavour {
            Flavour::Windows => vec![FR, FR_WINDOWS],
            Flavour::Linux => vec![FR, FR_LINUX],
            Flavour::Mac => vec![FR_MAC],
            Flavour::Other => vec![FR, FR_OTHER],
        },
        flavour,
    )
}

fn build(sheets: &[&str], flavour: Flavour) -> Keys {
    let mut keys = Keys::from([
        ('\n', vec![Stroke::new(0, 0x28)]),
        ('\t', vec![Stroke::new(0, 0x2b)]),
        (' ', vec![SPACE]),
    ]);
    let mut dead = HashMap::new();
    for line in sheets.iter().flat_map(|sheet| sheet.lines()).filter(|line| !line.is_empty()) {
        let mut words = line.split(' ');
        let usage = words.next().and_then(|w| u8::from_str_radix(w, 16).ok()).expect("a key starts with its usage");
        for (word, mods) in words.zip([0, SHIFT, RIGHT_ALT, SHIFT | RIGHT_ALT]) {
            let stroke = Stroke::new(mods, usage);
            match (word, word.strip_prefix("dead")) {
                ("--", _) => {}
                (_, Some(accent)) => _ = dead.entry(only_char(accent)).or_insert(stroke),
                // The plainest of the ways to type a character is on the first sheet, or has fewer modifiers.
                _ => _ = keys.entry(only_char(word)).or_insert(vec![stroke]),
            }
        }
    }
    for (accent, letters) in ACCENTS {
        let Some(&dead) = dead.get(&accent) else { continue };
        // Alone, it is the accent then a space; Linux makes " and ' of some of them, and wants the accent twice.
        keys.entry(accent).or_insert(vec![dead, if flavour == Flavour::Linux { dead } else { SPACE }]);
        let letters: Vec<char> = letters.chars().collect();
        for pair in letters.chunks(2) {
            // The French layout of Windows does not know this one.
            if flavour == Flavour::Windows && pair[1] == 'Ÿ' {
                continue;
            }
            let letter = keys[&pair[0]][0];
            keys.entry(pair[1]).or_insert(vec![dead, letter]);
        }
    }
    keys
}

fn only_char(word: &str) -> char {
    let mut chars = word.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => c,
        _ => panic!("{word:?} is not one character"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Flavour; 4] = [Flavour::Windows, Flavour::Linux, Flavour::Mac, Flavour::Other];

    #[test]
    fn every_layout_types_ascii() {
        for flavour in ALL {
            for (name, keys) in [("us", us(flavour)), ("fr", fr(flavour))] {
                let missing: String = (' '..='~').filter(|c| !keys.contains_key(c)).collect();
                assert_eq!(missing, "", "{name} on {flavour:?}");
            }
        }
    }

    #[test]
    fn french_text_is_typed_on_every_system() {
        for flavour in [Flavour::Windows, Flavour::Linux, Flavour::Mac] {
            let keys = fr(flavour);
            let missing: String = "éèàùçâêîôûëïü€§°£µ".chars().filter(|c| !keys.contains_key(c)).collect();
            assert_eq!(missing, "", "{flavour:?}");
        }
        let missing: String = "ÉÈÀÙ«»".chars().filter(|c| !fr(Flavour::Linux).contains_key(c)).collect();
        assert_eq!(missing, "");
        let missing: String = "ÉÈÀÙÇŒœ«»…".chars().filter(|c| !fr(Flavour::Mac).contains_key(c)).collect();
        assert_eq!(missing, "");
    }

    #[test]
    fn accents_wait_for_their_letter() {
        let (shift, altgr) = (SHIFT, RIGHT_ALT);
        let windows = fr(Flavour::Windows);
        assert_eq!(windows[&'ê'], [Stroke::new(0, 0x2f), Stroke::new(0, 0x08)]);
        assert_eq!(windows[&'Ï'], [Stroke::new(shift, 0x2f), Stroke::new(shift, 0x0c)]);
        assert_eq!(windows[&'~'], [Stroke::new(altgr, 0x1f), SPACE]);
        assert_eq!(windows[&'^'], [Stroke::new(altgr, 0x26)], "AltGr and 9 give it at once");
        assert_eq!(windows[&'é'], [Stroke::new(0, 0x1f)], "it has a key of its own");
        assert_eq!(fr(Flavour::Linux)[&'~'], [Stroke::new(altgr, 0x1f)]);
        assert!(!fr(Flavour::Other).contains_key(&'ê'));
        // On a Mac, the symbols that a PC's keyboard would get wrong.
        let mac = fr(Flavour::Mac);
        assert_eq!(mac[&'-'], [Stroke::new(0, 0x2e)]);
        assert_eq!(mac[&'_'], [Stroke::new(shift, 0x2e)]);
        assert_eq!(mac[&'!'], [Stroke::new(0, 0x25)]);
        assert_eq!(mac[&'@'], [Stroke::new(altgr, 0x31)]);
        assert_eq!(mac[&'\\'], [Stroke::new(shift | altgr, 0x37)]);
    }

    #[test]
    fn no_key_is_written_twice_on_a_sheet() {
        for sheet in [US, US_MAC, FR, FR_WINDOWS, FR_LINUX, FR_OTHER, FR_MAC] {
            let mut seen = std::collections::HashSet::new();
            for line in sheet.lines().filter(|l| !l.is_empty()) {
                assert!(seen.insert(&line[..2]), "{line}");
                assert!(line.split(' ').count() <= 5, "{line}");
            }
        }
    }
}
