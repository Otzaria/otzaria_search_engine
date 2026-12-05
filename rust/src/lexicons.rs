//! מילוני הרחבה לחיפוש המתקדם.
//!
//! שני מילונים חיים כאן, שניהם קריאה-בלבד אחרי הטעינה ושניהם ממפתחים
//! בצורת טרם-אינדקס (ללא ניקוד/טעמים, אותיות סופיות נשמרות) כדי שההרחבות
//! ניתנות להזרקה ישירה לשאילתה:
//!
//! * [`TranslationLexicon`] — תרגום ארמי↔עברי ברמת מילה בודדת (ראו למטה).
//! * [`AcronymLexicon`] — פענוח ראשי-תיבות דו-כיווני: ר"ת↔ביטוי רב-מילים.
//!   בניגוד לתרגום, הפענוח **רב-מילי** (`רמב"ם`↔`רבי משה בן מיימון`) ולכן
//!   אינו נכנס לערוץ ה-`alternative_words` החד-מילתי אלא נצרך כתת-שאילתת
//!   OR (ראו `SearchEngine::acronym_alternatives`). מפתח ה-ר"ת נשמר בצורתו
//!   נטולת-הגרשיים (`רמבם`), שמותאמת באינדקס לשתי הצורות דרך הטוקן-התאום.
//!
//! [`TranslationLexicon`] טוען את מילוני הארמית-עברית של אוצריא
//! (`assets/dictionary.json` בצד האפליקציה) ומגזר מהם מפת תרגומים
//! דו-כיוונית ברמת מילה בודדת. הקובץ מכיל כמה מילונים ("מילון פשיטא",
//! "מילון שיח ישראל", "מפירוש אונקלוס"...) — כולם ממוזגים. פורמט:
//!
//! ```json
//! { "מילון פשיטא": [ { "אִיתָא": "יש" }, { "אברא": "{אַבָּרָא} אמת. *** {אֲבָרָא } אבר, עופרת." } ] }
//! ```
//!
//! ערך הביאור עשוי לשאת סימון פנימי: בלוקי `{...}` (הצורה המנוקדת), סוגריים
//! `(...)` (הערות), ו-`***` שמפריד משמעויות. משמעות מפורקת גם על פסיקים
//! ונקודות; רק פריט שהוא **מילה בודדת** אחרי הניקוי נכנס למפה — ביאור
//! רב-מילי ("על שוכריהם") אינו תרגום ברמת מילה ולכן מדולג.
//!
//! המפות מפתחיהן וערכיהן בצורת טרם-אינדקס (ללא ניקוד, אותיות סופיות
//! נשמרות), כך שההרחבות ניתנות להזרקה ישירה כמילים-חלופיות של השאילתה.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::hebrew_query::{normalize_for_index, split_query_words, strip_quote_chars};

/// תקרת תרגומים שמוזרקים למילה אחת (שני הכיוונים יחד). מעבר לה — נחתך;
/// הערכים הראשונים במילון מנצחים (סדר הקובץ).
pub const MAX_TRANSLATION_EXPANSIONS: usize = 16;

/// מילון תרגום ארמי↔עברי דו-כיווני, קריאה-בלבד אחרי הטעינה.
pub struct TranslationLexicon {
    /// ערך-ראש ארמי → מילות התרגום העבריות שלו.
    forward: HashMap<String, Vec<String>>,
    /// מילה עברית → ערכי-הראש הארמיים שהיא מתרגמת.
    reverse: HashMap<String, Vec<String>>,
}

impl TranslationLexicon {
    /// טוען את קובץ ה-JSON. שגיאת קריאה/פורמט מוחזרת כ-`Err`; קובץ תקין
    /// בלי אף זוג שמיש נחשב תקין (מילון ריק).
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read(path)
            .with_context(|| format!("reading translation dictionary at {}", path.display()))?;
        Self::from_slice(&raw)
    }

    /// כמו [`Self::load`], מתוכן הקובץ.
    pub fn from_slice(raw: &[u8]) -> Result<Self> {
        let json: Value =
            serde_json::from_slice(raw).context("translation dictionary is not valid JSON")?;
        // המפתחות העליונים הם שמות מילונים ("מילון פשיטא", "מילון שיח
        // ישראל"...) — כולם ממוזגים. חשוב: לא "הערך הראשון" — מפת
        // serde_json ממוינת אלפביתית (אין preserve_order), כך שלקיחת
        // הראשון טענה בפועל את "מושגים ואישים" (ערך יחיד) והפילה את כל
        // התרגומים בשקט.
        let dictionaries = json
            .as_object()
            .context("translation dictionary: expected a top-level {name: [entries]} object")?;
        let entries = dictionaries.values().filter_map(Value::as_array).flatten();

        let mut forward: HashMap<String, Vec<String>> = HashMap::new();
        let mut reverse: HashMap<String, Vec<String>> = HashMap::new();
        for entry in entries {
            let Some(map) = entry.as_object() else {
                continue;
            };
            for (headword, gloss) in map {
                let Some(gloss) = gloss.as_str() else {
                    continue;
                };
                let head = normalize_entry_word(headword);
                if head.is_empty() {
                    continue;
                }
                for word in gloss_translation_words(gloss) {
                    push_capped(&mut forward, &head, &word);
                    push_capped(&mut reverse, &word, &head);
                }
            }
        }
        Ok(Self { forward, reverse })
    }

    /// תרגומי המילה בשני הכיוונים (ארמי→עברי ועברי→ארמי), בסדר המילון,
    /// ללא המילה עצמה, עד `cap` פריטים.
    pub fn expansions(&self, token: &str, cap: usize) -> Vec<String> {
        let key = normalize_entry_word(token);
        let mut out: Vec<String> = Vec::new();
        for list in [self.forward.get(&key), self.reverse.get(&key)]
            .into_iter()
            .flatten()
        {
            for word in list {
                if *word != key && !out.contains(word) {
                    out.push(word.clone());
                    if out.len() >= cap {
                        return out;
                    }
                }
            }
        }
        out
    }

    /// מספר ערכי-הראש (לצורכי לוג/בדיקות).
    pub fn len(&self) -> usize {
        self.forward.len()
    }
}

fn push_capped(map: &mut HashMap<String, Vec<String>>, key: &str, value: &str) {
    if key == value {
        return;
    }
    let list = map.entry(key.to_string()).or_default();
    if list.len() < MAX_TRANSLATION_EXPANSIONS && !list.iter().any(|v| v == value) {
        list.push(value.to_string());
    }
}

/// מנרמל מילת-ערך לצורת טרם-אינדקס: הסרת ניקוד/טעמים וקיפולים, בלי
/// גרש/גרשיים (שאינם חלק ממילות המילון הזה).
fn normalize_entry_word(word: &str) -> String {
    normalize_for_index(word.trim())
}

/// מפרק ביאור למילות תרגום בודדות: מסיר בלוקי `{...}` ו-`(...)`, מפצל על
/// `***`, פסיקים, נקודות ונקודה-פסיק, ושומר רק פריטים בני מילה אחת.
fn gloss_translation_words(gloss: &str) -> Vec<String> {
    let mut cleaned = String::with_capacity(gloss.len());
    let mut depth_curly = 0usize;
    let mut depth_paren = 0usize;
    for c in gloss.chars() {
        match c {
            '{' => depth_curly += 1,
            '}' => depth_curly = depth_curly.saturating_sub(1),
            '(' => depth_paren += 1,
            ')' => depth_paren = depth_paren.saturating_sub(1),
            _ if depth_curly == 0 && depth_paren == 0 => cleaned.push(c),
            _ => {}
        }
    }

    let mut out = Vec::new();
    for meaning in cleaned.split("***") {
        for piece in meaning.split([',', ';', '.', ':']) {
            let word = piece.trim();
            if word.is_empty() || word.split_whitespace().count() != 1 {
                continue;
            }
            let normalized = normalize_entry_word(word);
            // פריט בלי אות אחת (למשל "*" שמסמן ערך חסר בקובץ) אינו תרגום, ואסור
            // שיוזרק כהרחבה לשאילתה ויתפוס מקום מתוך תקרת ההרחבות.
            if normalized.chars().any(char::is_alphabetic) && !out.contains(&normalized) {
                out.push(normalized);
            }
        }
    }
    out
}

// ── פענוח ראשי-תיבות (דו-כיווני) ─────────────────────────────────────────────

/// תקרת פענוחים שנשקלים לר"ת אחד (או ר"תים לביטוי אחד). מעבר לה — נחתך;
/// הפריטים הראשונים בקובץ מנצחים.
pub const MAX_ACRONYM_EXPANSIONS: usize = 16;

/// מילון פענוח ראשי-תיבות דו-כיווני, קריאה-בלבד אחרי הטעינה.
///
/// פורמט הקובץ (`assets/Acronyms.json` בצד האפליקציה): מפה שטוחה של ר"ת →
/// רשימת פענוחים אפשריים (רב-משמעי):
///
/// ```json
/// { "א\"ב": ["אין בו", "איכא בנייהו", "איסורי ביאה"], "רמב\"ם": ["רבי משה בן מיימון"] }
/// ```
pub struct AcronymLexicon {
    /// ר"ת נטול-גרשיים → פענוחיו, כל פענוח כרשימת מילים בצורת טרם-אינדקס.
    forward: HashMap<String, Vec<Vec<String>>>,
    /// פענוח (מילים מחוברות ברווח) → ר"תים נטולי-גרשיים שהוא פותח.
    reverse: HashMap<String, Vec<String>>,
}

impl AcronymLexicon {
    /// טוען את קובץ ה-JSON. שגיאת קריאה/פורמט מוחזרת כ-`Err`; קובץ תקין
    /// בלי אף זוג שמיש נחשב תקין (מילון ריק).
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read(path)
            .with_context(|| format!("reading acronyms dictionary at {}", path.display()))?;
        Self::from_slice(&raw)
    }

    /// כמו [`Self::load`], מתוכן הקובץ.
    pub fn from_slice(raw: &[u8]) -> Result<Self> {
        let json: Value =
            serde_json::from_slice(raw).context("acronyms dictionary is not valid JSON")?;
        let obj = json
            .as_object()
            .context("acronyms dictionary: expected a top-level {acronym: [expansions]} object")?;

        let mut forward: HashMap<String, Vec<Vec<String>>> = HashMap::new();
        let mut reverse: HashMap<String, Vec<String>> = HashMap::new();
        for (acronym, expansions) in obj {
            // מפתח הר"ת נשמר נטול-גרשיים — הצורה שהאינדקס מטמיע לכל ר"ת
            // (הטוקן-התאום) ושאליה השאילתה מנרמלת.
            let key = strip_quote_chars(&normalize_for_index(acronym));
            if key.is_empty() {
                continue;
            }
            let Some(list) = expansions.as_array() else {
                continue;
            };
            for expansion in list {
                let Some(text) = expansion.as_str() else {
                    continue;
                };
                // מילות הפענוח בצורת טרם-אינדקס, בדיוק כמו שיפוצל טוקן שאילתה.
                let words = split_query_words(&normalize_for_index(text));
                // פענוח חד-מילי אינו מוסיף מעבר להתאמת הטוקן-התאום שכבר
                // באינדקס — מדולג כדי לא לנפח את המילון בלי תועלת.
                if words.len() < 2 {
                    continue;
                }
                push_expansion(&mut forward, &key, &words);
                let joined = words.join(" ");
                push_capped(&mut reverse, &joined, &key);
            }
        }
        Ok(Self { forward, reverse })
    }

    /// כיוון א' (ר"ת→פענוח): פענוחי הר"ת, כל אחד כרשימת מילים, עד `cap`.
    /// `token` צפוי כבר בצורת טרם-אינדקס; גרשיים שנותרו מוסרים ליתר ביטחון.
    pub fn expand(&self, token: &str, cap: usize) -> Vec<Vec<String>> {
        let key = strip_quote_chars(token);
        self.forward
            .get(&key)
            .map(|list| list.iter().take(cap).cloned().collect())
            .unwrap_or_default()
    }

    /// כיוון ב' (פענוח→ר"ת): הר"תים שרצף המילים הנתון פותח, עד `cap`.
    /// `words` צפויות בצורת טרם-אינדקס (כמו פלט `split_query_words`).
    pub fn acronyms_for(&self, words: &[String], cap: usize) -> Vec<String> {
        if words.len() < 2 {
            return Vec::new();
        }
        let joined = words.join(" ");
        self.reverse
            .get(&joined)
            .map(|list| list.iter().take(cap).cloned().collect())
            .unwrap_or_default()
    }

    /// מספר הר"תים במילון (לצורכי לוג/בדיקות).
    pub fn len(&self) -> usize {
        self.forward.len()
    }
}

/// מוסיף פענוח למפת ה-forward, ללא כפילויות ועד [`MAX_ACRONYM_EXPANSIONS`].
fn push_expansion(map: &mut HashMap<String, Vec<Vec<String>>>, key: &str, words: &[String]) {
    let list = map.entry(key.to_string()).or_default();
    if list.len() < MAX_ACRONYM_EXPANSIONS && !list.iter().any(|w| w == words) {
        list.push(words.to_vec());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn lexicon_from(json: &str) -> TranslationLexicon {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(json.as_bytes()).unwrap();
        TranslationLexicon::load(file.path()).unwrap()
    }

    const SAMPLE: &str = r#"{
        "מילון פשיטא": [
            { "אִיתָא": "יש" },
            { "אבא": "יער" },
            { "אאגורייהו": "{אַאָגוּרַיְיהוּ} על שוכריהם" },
            { "אברא": "{אַבָּרָא} אמת. *** {אֲבָרָא } אבר, עופרת." }
        ]
    }"#;

    #[test]
    fn loads_and_translates_both_directions() {
        let lex = lexicon_from(SAMPLE);
        // ערך-ראש מנוקד מנורמל; ארמי→עברי.
        assert_eq!(lex.expansions("איתא", 16), vec!["יש"]);
        // עברי→ארמי.
        assert_eq!(lex.expansions("יש", 16), vec!["איתא"]);
        assert_eq!(lex.expansions("יער", 16), vec!["אבא"]);
        // ריבוי משמעויות (***) ופיצול פסיקים.
        assert_eq!(lex.expansions("אברא", 16), vec!["אמת", "אבר", "עופרת"]);
        assert_eq!(lex.expansions("עופרת", 16), vec!["אברא"]);
    }

    #[test]
    fn multiword_glosses_are_skipped() {
        let lex = lexicon_from(SAMPLE);
        // "על שוכריהם" — ביאור רב-מילי, לא תרגום ברמת מילה.
        assert!(lex.expansions("אאגורייהו", 16).is_empty());
        assert!(lex.expansions("שוכריהם", 16).is_empty());
    }

    #[test]
    fn glosses_without_a_letter_are_not_translations() {
        // "*" ו-"(סימן)" הם ערכי מילוי בקובצי המילון: אין בהם תרגום, והם
        // לא נכנסים כהרחבה בשום כיוון (גם לא מילה אמיתית לצד מילוי).
        let lex = lexicon_from(
            r#"{
                "מילון שיח ישראל": [
                    { "אל''ף": "*" },
                    { "ביט''ל": "(סימן)" },
                    { "אבגד": "*, אמת" },
                    { "הדבר": "* *** נכון" }
                ]
            }"#,
        );
        assert!(lex.expansions("*", 16).is_empty());
        assert!(lex.expansions("אל''ף", 16).is_empty());
        assert!(lex.expansions("ביט''ל", 16).is_empty());
        assert_eq!(lex.expansions("אבגד", 16), vec!["אמת"]);
        assert_eq!(lex.expansions("אמת", 16), vec!["אבגד"]);
        assert_eq!(lex.expansions("הדבר", 16), vec!["נכון"]);
    }

    #[test]
    fn cap_and_unknown_token() {
        let lex = lexicon_from(SAMPLE);
        assert_eq!(lex.expansions("אברא", 1), vec!["אמת"]);
        assert!(lex.expansions("מילה־שאיננה", 16).is_empty());
    }

    #[test]
    fn all_dictionaries_are_merged() {
        // רגרסיה: dictionary.json האמיתי מכיל כמה מילונים, ומפת serde_json
        // ממוינת אלפביתית — "מושגים ואישים" (ו' לפני י') קודם ל"מילון
        // פשיטא". לקיחת המילון "הראשון" בלבד טענה אותו במקום את התרגומים,
        // וכל האפשרות מתה בשקט (הכא↔כאן לא עבד).
        let lex = lexicon_from(
            r#"{
                "מילון פשיטא": [ { "הכא": "כאן" } ],
                "מילון שיח ישראל": [ { "התם": "שם" } ],
                "מושגים ואישים": [ { "אביי": "אמורא בדור הרביעי" } ]
            }"#,
        );
        // נטען מכל המילונים, לא רק מהראשון-אלפביתית.
        assert_eq!(lex.expansions("הכא", 16), vec!["כאן"]);
        assert_eq!(lex.expansions("כאן", 16), vec!["הכא"]);
        assert_eq!(lex.expansions("שם", 16), vec!["התם"]);
        // ביאור רב-מילי ("אמורא בדור הרביעי") עדיין מדולג.
        assert!(lex.expansions("אביי", 16).is_empty());
    }

    #[test]
    fn from_slice_matches_load() {
        let file = {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            file.write_all(SAMPLE.as_bytes()).unwrap();
            file
        };
        let (loaded, parsed) = (
            TranslationLexicon::load(file.path()).unwrap(),
            TranslationLexicon::from_slice(SAMPLE.as_bytes()).unwrap(),
        );
        assert_eq!(loaded.forward, parsed.forward);
        assert_eq!(loaded.reverse, parsed.reverse);
        let acronyms = AcronymLexicon::from_slice(ACR_SAMPLE.as_bytes()).unwrap();
        assert_eq!(acronyms.forward, acronyms_from(ACR_SAMPLE).forward);
        assert_eq!(acronyms.reverse, acronyms_from(ACR_SAMPLE).reverse);
        assert!(TranslationLexicon::from_slice(b"\xff").is_err());
    }

    #[test]
    fn load_rejects_garbage() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"not json").unwrap();
        assert!(TranslationLexicon::load(file.path()).is_err());
    }

    // ── AcronymLexicon ──────────────────────────────────────────────────────

    fn acronyms_from(json: &str) -> AcronymLexicon {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(json.as_bytes()).unwrap();
        AcronymLexicon::load(file.path()).unwrap()
    }

    const ACR_SAMPLE: &str = r#"{
        "א\"ב": ["אין בו", "איכא בנייהו", "איסורי ביאה"],
        "רמב\"ם": ["רבי משה בן מיימון"],
        "וכו'": ["וכולי"]
    }"#;

    #[test]
    fn acronym_expands_forward_bidirectional() {
        let lex = acronyms_from(ACR_SAMPLE);
        // כיוון א' — ר"ת (בצורה נטולת-גרשיים, כפי שהשאילתה מנרמלת) → פענוחים.
        assert_eq!(
            lex.expand("אב", 16),
            vec![
                vec!["אין".to_string(), "בו".to_string()],
                vec!["איכא".to_string(), "בנייהו".to_string()],
                vec!["איסורי".to_string(), "ביאה".to_string()],
            ]
        );
        // גרשיים שנותרו בטוקן מוסרים בעת החיפוש.
        assert_eq!(lex.expand("א\"ב", 16), lex.expand("אב", 16));
        assert_eq!(
            lex.expand("רמבם", 16),
            vec![vec![
                "רבי".to_string(),
                "משה".to_string(),
                "בן".to_string(),
                "מיימון".to_string()
            ]]
        );
    }

    #[test]
    fn acronym_reverse_phrase_to_acronym() {
        let lex = acronyms_from(ACR_SAMPLE);
        // כיוון ב' — רצף מילות הפענוח → הר"ת נטול-הגרשיים.
        let words = ["איכא".to_string(), "בנייהו".to_string()];
        assert_eq!(lex.acronyms_for(&words, 16), vec!["אב"]);
        let words = [
            "רבי".to_string(),
            "משה".to_string(),
            "בן".to_string(),
            "מיימון".to_string(),
        ];
        assert_eq!(lex.acronyms_for(&words, 16), vec!["רמבם"]);
    }

    #[test]
    fn acronym_single_word_expansion_skipped() {
        // פענוח חד-מילי ("וכולי") אינו מוסיף מעבר לטוקן-התאום — מדולג.
        let lex = acronyms_from(ACR_SAMPLE);
        assert!(lex.expand("וכו", 16).is_empty());
        assert!(lex.acronyms_for(&["וכולי".to_string()], 16).is_empty());
    }

    #[test]
    fn acronym_cap_and_unknown() {
        let lex = acronyms_from(ACR_SAMPLE);
        assert_eq!(
            lex.expand("אב", 1),
            vec![vec!["אין".to_string(), "בו".to_string()]]
        );
        assert!(lex.expand("שאיננו", 16).is_empty());
        assert!(lex
            .acronyms_for(&["מילה".to_string(), "אקראית".to_string()], 16)
            .is_empty());
    }

    #[test]
    fn acronym_load_rejects_garbage() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"not json").unwrap();
        assert!(AcronymLexicon::load(file.path()).is_err());
    }

    // ── Allocation gates ────────────────────────────────────────────────────

    /// A deterministic Hebrew word for `n` (base 22 over the letters).
    fn word(mut n: usize) -> String {
        const LETTERS: [char; 22] = [
            'א', 'ב', 'ג', 'ד', 'ה', 'ו', 'ז', 'ח', 'ט', 'י', 'כ', 'ל', 'מ', 'נ', 'ס', 'ע', 'פ',
            'צ', 'ק', 'ר', 'ש', 'ת',
        ];
        let mut out = String::new();
        loop {
            out.push(LETTERS[n % 22]);
            n /= 22;
            if n == 0 {
                return out;
            }
        }
    }

    /// The shape of the app's `dictionary.json`: 4 dictionaries, 11,356 one-key entries.
    fn translation_shaped_json() -> String {
        let dictionaries: serde_json::Map<String, Value> = (0..4)
            .map(|d| {
                let entries = (0..2839)
                    .map(|i| {
                        let n = d * 2839 + i;
                        let gloss = format!(
                            "{{{}}} {}, {}. *** {} {}",
                            word(n + 500),
                            word(n * 3 + 7),
                            word(n * 5 + 11),
                            word(n * 7 + 13),
                            word(n + 1)
                        );
                        serde_json::json!({ word(n + 1000): gloss })
                    })
                    .collect();
                (format!("מילון {d}"), Value::Array(entries))
            })
            .collect();
        Value::Object(dictionaries).to_string()
    }

    /// The shape of the app's `search_acronyms.json`: 13,165 acronyms, ~2.2 expansions each.
    fn acronyms_shaped_json() -> String {
        let acronyms: serde_json::Map<String, Value> = (0..13_165)
            .map(|i| {
                let mut key = word(i + 484);
                let last = key.pop().unwrap();
                key.push('"');
                key.push(last);
                let expansions = (0..if i % 5 == 0 { 3 } else { 2 })
                    .map(|e| {
                        let words: Vec<String> = (0..2 + (i + e) % 3)
                            .map(|w| word(i * 7 + e * 3 + w))
                            .collect();
                        Value::String(words.join(" "))
                    })
                    .collect();
                (key, Value::Array(expansions))
            })
            .collect();
        Value::Object(acronyms).to_string()
    }

    // Measured (rustc 1.97, 64-bit): translation 19.7 MB total / 14.3 MB peak, acronyms
    // 30.3 MB / 17.3 MB.
    const MIB: usize = 1 << 20;
    const TRANSLATION_TOTAL_CEILING: usize = 28 * MIB;
    const TRANSLATION_PEAK_CEILING: usize = 20 * MIB;
    const ACRONYMS_TOTAL_CEILING: usize = 43 * MIB;
    const ACRONYMS_PEAK_CEILING: usize = 25 * MIB;

    fn measured<T>(name: &str, input: &[u8], load: impl FnOnce() -> T) -> (T, usize, usize) {
        let (lexicon, usage) = crate::allocation_counter::measure(load);
        let (total, peak) = (usage.bytes, usage.peak);
        println!(
            "{name}: input {} B, allocated {total} B, peak {peak} B",
            input.len()
        );
        (lexicon, total, peak)
    }

    #[test]
    fn lexicon_loading_allocations_stay_within_budget() {
        // About 1.5x the measured values: a second DOM or copy of the maps fails it.
        let json = translation_shaped_json();
        let (lexicon, total, peak) = measured("translation", json.as_bytes(), || {
            TranslationLexicon::from_slice(json.as_bytes()).unwrap()
        });
        assert_eq!(lexicon.len(), 11_356);
        assert!(total <= TRANSLATION_TOTAL_CEILING, "{total}");
        assert!(peak <= TRANSLATION_PEAK_CEILING, "{peak}");

        let json = acronyms_shaped_json();
        let (lexicon, total, peak) = measured("acronyms", json.as_bytes(), || {
            AcronymLexicon::from_slice(json.as_bytes()).unwrap()
        });
        assert_eq!(lexicon.len(), 13_165);
        assert!(total <= ACRONYMS_TOTAL_CEILING, "{total}");
        assert!(peak <= ACRONYMS_PEAK_CEILING, "{peak}");
    }

    /// The real app assets, when `OTZ_LEXICON_DIR` points at `otzaria/assets`; report-only.
    #[test]
    fn real_asset_lexicon_allocations() {
        let Some(dir) = std::env::var_os("OTZ_LEXICON_DIR") else {
            return;
        };
        let dir = Path::new(&dir);
        let raw = fs::read(dir.join("dictionary.json")).unwrap();
        let (translation, ..) = measured("dictionary.json", &raw, || {
            TranslationLexicon::from_slice(&raw).unwrap()
        });
        let raw = fs::read(dir.join("search_acronyms.json")).unwrap();
        let (acronyms, ..) = measured("search_acronyms.json", &raw, || {
            AcronymLexicon::from_slice(&raw).unwrap()
        });
        println!(
            "headwords {}, acronyms {}",
            translation.len(),
            acronyms.len()
        );
    }
}
