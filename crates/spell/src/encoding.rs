//! The text of a dictionary's file. Most are UTF-8; the older ones say which
//! of the one-byte encodings they are in, and the upper half of each of those
//! that a dictionary is still shipped in is written out here.

/// The upper part of a one-byte encoding: the characters of the last bytes
/// there are, up to 255.
struct Upper {
    names: &'static [&'static str],
    characters: &'static str,
}

const UPPER: &[Upper] = &[
    Upper {
        names: &["iso88591", "latin1"],
        characters: "\u{a0}¡¢£¤¥¦§¨©ª«¬\u{ad}®¯°±²³´µ¶·¸¹º»¼½¾¿ÀÁÂÃÄÅÆÇÈÉÊËÌÍÎÏÐÑÒÓÔÕÖ×ØÙÚÛÜÝÞßàáâãäåæçèéêëìíîïðñòóôõö÷øùúûüýþÿ",
    },
    Upper {
        names: &["iso88592", "latin2"],
        characters: "\u{a0}Ą˘Ł¤ĽŚ§¨ŠŞŤŹ\u{ad}ŽŻ°ą˛ł´ľśˇ¸šşťź˝žżŔÁÂĂÄĹĆÇČÉĘËĚÍÎĎĐŃŇÓÔŐÖ×ŘŮÚŰÜÝŢßŕáâăäĺćçčéęëěíîďđńňóôőö÷řůúűüýţ˙",
    },
    Upper {
        names: &["iso88595"],
        characters: "\u{a0}ЁЂЃЄЅІЇЈЉЊЋЌ\u{ad}ЎЏАБВГДЕЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯабвгдежзийклмнопрстуфхцчшщъыьэюя№ёђѓєѕіїјљњћќ§ўџ",
    },
    Upper {
        names: &["iso88597"],
        characters: "\u{a0}‘’£€₯¦§¨©ͺ«¬\u{ad}�―°±²³΄΅Ά·ΈΉΊ»Ό½ΎΏΐΑΒΓΔΕΖΗΘΙΚΛΜΝΞΟΠΡ�ΣΤΥΦΧΨΩΪΫάέήίΰαβγδεζηθικλμνξοπρςστυφχψωϊϋόύώ�",
    },
    Upper {
        names: &["iso88599"],
        characters: "\u{a0}¡¢£¤¥¦§¨©ª«¬\u{ad}®¯°±²³´µ¶·¸¹º»¼½¾¿ÀÁÂÃÄÅÆÇÈÉÊËÌÍÎÏĞÑÒÓÔÕÖ×ØÙÚÛÜİŞßàáâãäåæçèéêëìíîïğñòóôõö÷øùúûüışÿ",
    },
    Upper {
        names: &["iso885913"],
        characters: "\u{a0}”¢£¤„¦§Ø©Ŗ«¬\u{ad}®Æ°±²³“µ¶·ø¹ŗ»¼½¾æĄĮĀĆÄÅĘĒČÉŹĖĢĶĪĻŠŃŅÓŌÕÖ×ŲŁŚŪÜŻŽßąįāćäåęēčéźėģķīļšńņóōõö÷ųłśūüżž’",
    },
    Upper {
        names: &["iso885915"],
        characters: "\u{a0}¡¢£€¥Š§š©ª«¬\u{ad}®¯°±²³Žµ¶·ž¹º»ŒœŸ¿ÀÁÂÃÄÅÆÇÈÉÊËÌÍÎÏÐÑÒÓÔÕÖ×ØÙÚÛÜÝÞßàáâãäåæçèéêëìíîïðñòóôõö÷øùúûüýþÿ",
    },
    Upper {
        names: &["koi8r"],
        characters: "─│┌┐└┘├┤┬┴┼▀▄█▌▐░▒▓⌠■∙√≈≤≥\u{a0}⌡°²·÷═║╒ё╓╔╕╖╗╘╙╚╛╜╝╞╟╠╡Ё╢╣╤╥╦╧╨╩╪╫╬©юабцдефгхийклмнопярстужвьызшэщчъЮАБЦДЕФГХИЙКЛМНОПЯРСТУЖВЬЫЗШЭЩЧЪ",
    },
    Upper {
        names: &["koi8u"],
        characters: "─│┌┐└┘├┤┬┴┼▀▄█▌▐░▒▓⌠■∙√≈≤≥\u{a0}⌡°²·÷═║╒ёє╔ії╗╘╙╚╛ґ╝╞╟╠╡ЁЄ╣ІЇ╦╧╨╩╪Ґ╬©юабцдефгхийклмнопярстужвьызшэщчъЮАБЦДЕФГХИЙКЛМНОПЯРСТУЖВЬЫЗШЭЩЧЪ",
    },
    Upper {
        names: &["microsoftcp1251", "cp1251", "windows1251"],
        characters: "ЂЃ‚ѓ„…†‡€‰Љ‹ЊЌЋЏђ‘’“”•–—�™љ›њќћџ\u{a0}ЎўЈ¤Ґ¦§Ё©Є«¬\u{ad}®Ї°±Ііґµ¶·ё№є»јЅѕїАБВГДЕЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯабвгдежзийклмнопрстуфхцчшщъыьэюя",
    },
];

/// What `bytes` say in the encoding an affix file calls `name`; none for one
/// not known here. A byte that means nothing is a replacement character: it
/// spoils the word it is in and no other.
pub(crate) fn decode(bytes: &[u8], name: &str) -> Option<String> {
    let name: String = (name.chars())
        .filter(char::is_ascii_alphanumeric)
        .map(|ch| ch.to_ascii_lowercase())
        .collect();

    if name.is_empty() || name == "utf8" {
        return Some(String::from_utf8_lossy(bytes).into_owned());
    }

    let upper = (UPPER.iter()).find(|upper| upper.names.contains(&name.as_str()))?;
    let characters: Vec<char> = upper.characters.chars().collect();
    let first = 256 - characters.len();

    let read = |byte: &u8| match usize::from(*byte).checked_sub(first) {
        Some(place) => characters[place],
        None if byte.is_ascii() => char::from(*byte),
        None => char::REPLACEMENT_CHARACTER,
    };

    Some(bytes.iter().map(read).collect())
}

/// The encoding an affix file says it and its words are in: UTF-8 where it
/// says none.
pub(crate) fn named(aff: &[u8]) -> String {
    (aff.split(|byte| *byte == b'\n'))
        .find_map(|line| line.trim_ascii().strip_prefix(b"SET"))
        .map(|name| String::from_utf8_lossy(name.trim_ascii()).into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_holds_a_character_for_each_byte_it_covers() {
        for upper in UPPER {
            let count = upper.characters.chars().count();

            assert!(count == 96 || count == 128, "{:?}: {count}", upper.names);
        }
    }

    #[test]
    fn a_file_reads_in_the_encoding_it_names() {
        assert_eq!(named(b"# a file\r\nSET ISO8859-2\r\nTRY a\n"), "ISO8859-2");
        assert_eq!(named(b"TRY a\n"), "");

        let read = |bytes: &[u8], name| decode(bytes, name).unwrap();

        assert_eq!(read(b"stra\xdfe", "ISO8859-1"), "straße");
        assert_eq!(read(b"\xbf\xf3\xb3w", "ISO8859-2"), "żółw");
        assert_eq!(read(b"\xcd\xc9\xd2", "KOI8-R"), "мир");
        assert_eq!(read(b"\xea\xe8\xbf\xe2", "microsoft-cp1251"), "київ");
        assert_eq!(read("київ".as_bytes(), ""), "київ");
        assert_eq!(decode(b"a", "TIS620-2533"), None);
    }
}
