//! The Snowball stemmers of the extension's libstemmer, translated to Rust by tools/translate_snowball.py.
//! Generated; do not edit.

#![allow(
    non_upper_case_globals,
    non_snake_case,
    unused_labels,
    unused_assignments,
    unused_mut,
    unused_variables,
    unused_parens,
    unreachable_code,
    unused_braces,
    dead_code,
    clippy::all
)]

pub mod runtime;
mod arabic;
mod armenian;
mod basque;
mod catalan;
mod czech;
mod danish;
mod dutch;
mod dutch_porter;
mod english;
mod esperanto;
mod estonian;
mod finnish;
mod french;
mod german;
mod greek;
mod hindi;
mod hungarian;
mod indonesian;
mod irish;
mod italian;
mod lithuanian;
mod nepali;
mod norwegian;
mod persian;
mod polish;
mod porter;
mod portuguese;
mod romanian;
mod russian;
mod serbian;
mod sesotho;
mod spanish;
mod swedish;
mod tamil;
mod turkish;
mod yiddish;

/// `algorithm_names`: what `sb_stemmer_list` gives, the names the error of an unknown stemmer lists.
pub const ALGORITHM_NAMES: &[&str] = &["arabic", "armenian", "basque", "catalan", "czech", "danish", "dutch", "dutch_porter", "english", "esperanto", "estonian", "finnish", "french", "german", "greek", "hindi", "hungarian", "indonesian", "irish", "italian", "lithuanian", "nepali", "norwegian", "persian", "polish", "porter", "portuguese", "romanian", "russian", "serbian", "sesotho", "spanish", "swedish", "tamil", "turkish", "yiddish"];

/// `sb_stemmer_new(name, "UTF_8")` and `sb_stemmer_stem`: `word` stemmed by the stemmer `name` (one of
/// libstemmer's names or aliases), or `None` if there is no such stemmer.
pub fn stem(name: &str, word: &[u8]) -> Option<Vec<u8>> {
    macro_rules! run {
        ($lang:ident) => {{
            let mut z = $lang::Z::default();
            z.e.set_current(word);
            $lang::stem(&mut z);
            z.e.p.truncate(z.e.l as usize);
            Some(z.e.p)
        }};
    }
    match name {
        "ar" | "ara" | "arabic" => run!(arabic),
        "arm" | "armenian" | "hy" | "hye" => run!(armenian),
        "baq" | "basque" | "eu" | "eus" => run!(basque),
        "ca" | "cat" | "catalan" => run!(catalan),
        "ces" | "cs" | "cze" | "czech" => run!(czech),
        "da" | "dan" | "danish" => run!(danish),
        "dut" | "dutch" | "kraaij_pohlmann" | "nl" | "nld" => run!(dutch),
        "dutch_porter" => run!(dutch_porter),
        "en" | "eng" | "english" => run!(english),
        "eo" | "epo" | "esperanto" => run!(esperanto),
        "est" | "estonian" | "et" => run!(estonian),
        "fi" | "fin" | "finnish" => run!(finnish),
        "fr" | "fra" | "fre" | "french" => run!(french),
        "de" | "deu" | "ger" | "german" => run!(german),
        "el" | "ell" | "gre" | "greek" => run!(greek),
        "hi" | "hin" | "hindi" => run!(hindi),
        "hu" | "hun" | "hungarian" => run!(hungarian),
        "id" | "ind" | "indonesian" => run!(indonesian),
        "ga" | "gle" | "irish" => run!(irish),
        "it" | "ita" | "italian" => run!(italian),
        "lit" | "lithuanian" | "lt" => run!(lithuanian),
        "ne" | "nep" | "nepali" => run!(nepali),
        "no" | "nor" | "norwegian" => run!(norwegian),
        "fa" | "fas" | "pers" | "persian" => run!(persian),
        "pl" | "pol" | "polish" => run!(polish),
        "porter" => run!(porter),
        "por" | "portuguese" | "pt" => run!(portuguese),
        "ro" | "romanian" | "ron" | "rum" => run!(romanian),
        "ru" | "rus" | "russian" => run!(russian),
        "serbian" | "sr" | "srp" => run!(serbian),
        "sesotho" | "sot" | "st" => run!(sesotho),
        "es" | "esl" | "spa" | "spanish" => run!(spanish),
        "sv" | "swe" | "swedish" => run!(swedish),
        "ta" | "tam" | "tamil" => run!(tamil),
        "tr" | "tur" | "turkish" => run!(turkish),
        "yi" | "yid" | "yiddish" => run!(yiddish),
        _ => None,
    }
}
