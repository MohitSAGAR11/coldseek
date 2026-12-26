//! The LaTeX and Unicode notations that arXiv metadata mixes freely.
//!
//! Every parser here takes the text at the current position and returns what it
//! recognized plus the number of bytes that covers, or `None` to leave the text
//! to the ordinary word rules.

const GREEK: [(char, &str); 24] = [
    ('α', "alpha"),
    ('β', "beta"),
    ('γ', "gamma"),
    ('δ', "delta"),
    ('ε', "epsilon"),
    ('ζ', "zeta"),
    ('η', "eta"),
    ('θ', "theta"),
    ('ι', "iota"),
    ('κ', "kappa"),
    ('λ', "lambda"),
    ('μ', "mu"),
    ('ν', "nu"),
    ('ξ', "xi"),
    ('ο', "omicron"),
    ('π', "pi"),
    ('ρ', "rho"),
    ('σ', "sigma"),
    ('τ', "tau"),
    ('υ', "upsilon"),
    ('φ', "phi"),
    ('χ', "chi"),
    ('ψ', "psi"),
    ('ω', "omega"),
];

/// Greek letters are spelled out, so `α` and `\alpha` become the same term.
pub(crate) fn greek_letter(c: char) -> Option<&'static str> {
    let lower = match c {
        'ς' => 'σ',
        'µ' => 'μ', // The micro sign is a separate character from the letter.
        'ϵ' => 'ε',
        'ϕ' => 'φ',
        _ => c.to_lowercase().next()?,
    };
    GREEK.iter().find(|(letter, _)| *letter == lower).map(|(_, name)| *name)
}

/// A command such as `\alpha` or `\mathcal`. Only Greek letters carry meaning a
/// reader would search for. The rest is markup, so its name is `None`.
pub(crate) fn command(text: &str) -> Option<(Option<&'static str>, usize)> {
    let body = text.strip_prefix('\\')?;
    let len = body.bytes().take_while(u8::is_ascii_alphabetic).count();
    if len == 0 {
        return None;
    }
    let name = body[..len].to_ascii_lowercase();
    let base = name.strip_prefix("var").unwrap_or(&name);
    Some((GREEK.iter().find(|(_, n)| *n == base).map(|(_, n)| *n), len + 1))
}

/// An accented letter: `\"o`, `\"{o}`, `{\"o}`, `\H{o}`, or a special one such as
/// `{\o}`. The accent itself is dropped, as `fold` does for Unicode.
pub(crate) fn accent(text: &str) -> Option<(&str, usize)> {
    let outer = usize::from(text.starts_with('{'));
    let body = text[outer..].strip_prefix('\\')?;
    let (letters, len) = accented(body).or_else(|| if outer == 1 { special(body) } else { None })?;
    let end = outer + 1 + len;
    if outer == 1 && !text[end..].starts_with('}') {
        return None;
    }
    Some((letters, end + outer))
}

fn accented(body: &str) -> Option<(&str, usize)> {
    let mark = *body.as_bytes().first()?;
    let symbol = b"\"'`^~=.".contains(&mark);
    if !symbol && !b"Hcvukrdbt".contains(&mark) {
        return None;
    }
    let braced = body[1..].starts_with('{');
    // `\c{c}` is an accent, but `\cos` is a command.
    if !symbol && !braced {
        return None;
    }
    // The dotless `\i` appears under accents: `\'{\i}`.
    let mut at = 1 + usize::from(braced);
    at += usize::from(body[at..].starts_with("\\i") || body[at..].starts_with("\\j"));
    if !body.as_bytes().get(at)?.is_ascii_alphabetic() {
        return None;
    }
    let end = at + 1;
    if braced && !body[end..].starts_with('}') {
        return None;
    }
    Some((&body[at..end], end + usize::from(braced)))
}

fn special(body: &str) -> Option<(&str, usize)> {
    let len = body.bytes().take_while(u8::is_ascii_alphabetic).count();
    let name = &body[..len];
    ["o", "O", "l", "L", "i", "ss", "ae", "AE", "oe", "OE", "aa", "AA"].contains(&name).then_some((name, len))
}

/// A numeric subscript glued to a formula: the `$_2$` in `H$_2$O`, or `_{10}`.
/// Returns the digits, so that "H2O" is one term in every notation.
pub(crate) fn subscript(text: &str) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    let skip = |at: usize, c: u8| at + usize::from(bytes.get(at) == Some(&c));
    let underscore = skip(skip(0, b'}'), b'$');
    if bytes.get(underscore) != Some(&b'_') {
        return None;
    }
    let start = skip(underscore + 1, b'{');
    let digits = bytes[start..].iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let end = start + digits;
    Some((&text[start..end], skip(skip(end, b'}'), b'$')))
}

/// Base letters for accented Latin ones, and plain digits for raised or lowered
/// ones. `None` keeps the character. `c` must be lowercase.
pub(crate) fn fold(c: char) -> Option<&'static str> {
    Some(match c {
        'à'..='å' | 'ā' | 'ă' | 'ą' => "a",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ð' | 'ď' | 'đ' => "d",
        'è'..='ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'ĥ' | 'ħ' => "h",
        'ì'..='ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'ĵ' => "j",
        'ķ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'ñ' | 'ń' | 'ņ' | 'ň' => "n",
        'ò'..='ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => "o",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' => "s",
        'ţ' | 'ť' | 'ŧ' | 'ț' => "t",
        'ù'..='ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'ŵ' => "w",
        'ý' | 'ÿ' | 'ŷ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        'æ' => "ae",
        'œ' => "oe",
        'ß' => "ss",
        'þ' => "th",
        '⁰' | '₀' => "0",
        '¹' | '₁' => "1",
        '²' | '₂' => "2",
        '³' | '₃' => "3",
        '⁴' | '₄' => "4",
        '⁵' | '₅' => "5",
        '⁶' | '₆' => "6",
        '⁷' | '₇' => "7",
        '⁸' | '₈' => "8",
        '⁹' | '₉' => "9",
        _ => return None,
    })
}
