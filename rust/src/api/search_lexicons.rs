//! The advanced-search dictionaries, parsed without holding the engine and then swapped in
//! by [`SearchEngine::install_search_lexicons`].
//!
//! [`SearchEngine::install_search_lexicons`]: crate::api::search_engine::SearchEngine::install_search_lexicons

use std::path::Path;
use std::sync::{Mutex, PoisonError};

use flutter_rust_bridge_macros::frb;
use log::{debug, warn};

use crate::lexicons::{AcronymLexicon, TranslationLexicon};

/// One dictionary for [`prepare_search_lexicons`]. When `bytes` are given they are parsed
/// instead of reading `path`, which then only names the dictionary in logs.
#[frb(non_opaque)]
#[derive(Clone, Debug)]
pub struct SearchLexiconInput {
    pub path: String,
    pub bytes: Option<Vec<u8>>,
}

/// Per dictionary: `Some(loaded)` if the install replaced it, `None` if it was left as is.
#[frb(non_opaque)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchLexiconsStatus {
    pub translation: Option<bool>,
    pub acronyms: Option<bool>,
}

/// Dictionaries parsed by [`prepare_search_lexicons`]. The first install takes them.
#[frb(opaque)]
pub struct PreparedSearchLexicons {
    lexicons: Mutex<Option<PreparedLexicons>>,
    // What the install replaced: freed with this handle, not under the engine lock.
    retired: Mutex<Retired>,
}

type Retired = (Option<TranslationLexicon>, Option<AcronymLexicon>);

/// For each dictionary given: the parsed one, or `None` when it failed to load (which clears
/// the installed one, as the path setters always did).
#[frb(ignore)]
pub(crate) struct PreparedLexicons {
    pub(crate) translation: Option<Option<TranslationLexicon>>,
    pub(crate) acronyms: Option<Option<AcronymLexicon>>,
}

impl PreparedSearchLexicons {
    #[frb(ignore)]
    pub(crate) fn take(&self) -> Option<PreparedLexicons> {
        self.lexicons
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    #[frb(ignore)]
    pub(crate) fn retire(
        &self,
        translation: Option<TranslationLexicon>,
        acronyms: Option<AcronymLexicon>,
    ) {
        *self.retired.lock().unwrap_or_else(PoisonError::into_inner) = (translation, acronyms);
    }
}

/// Parses the translation (`dictionary.json`) and acronyms dictionaries. It holds no engine,
/// so searches keep running during the parse; `install_search_lexicons` then swaps them in.
/// A dictionary left `None` keeps whatever the engine has.
pub fn prepare_search_lexicons(
    translation: Option<SearchLexiconInput>,
    acronyms: Option<SearchLexiconInput>,
) -> PreparedSearchLexicons {
    let lexicons = PreparedLexicons {
        translation: translation.map(|input| {
            let loaded = match &input.bytes {
                Some(bytes) => TranslationLexicon::from_slice(bytes),
                None => TranslationLexicon::load(Path::new(&input.path)),
            };
            logged(loaded, "translation", &input.path, |lexicon| {
                format!("{} headwords", lexicon.len())
            })
        }),
        acronyms: acronyms.map(|input| {
            let loaded = match &input.bytes {
                Some(bytes) => AcronymLexicon::from_slice(bytes),
                None => AcronymLexicon::load(Path::new(&input.path)),
            };
            logged(loaded, "acronyms", &input.path, |lexicon| {
                format!("{} acronyms", lexicon.len())
            })
        }),
    };
    PreparedSearchLexicons {
        lexicons: Mutex::new(Some(lexicons)),
        retired: Mutex::new((None, None)),
    }
}

fn logged<T>(
    loaded: anyhow::Result<T>,
    kind: &str,
    path: &str,
    size: impl FnOnce(&T) -> String,
) -> Option<T> {
    match loaded {
        Ok(lexicon) => {
            debug!("{kind} dictionary loaded from {path} ({})", size(&lexicon));
            Some(lexicon)
        }
        Err(err) => {
            warn!("{kind} dictionary unavailable at {path}: {err:#}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::search_engine::SearchEngine;
    use std::io::Write as _;

    const TRANSLATION: &str = r#"{ "מילון פשיטא": [ { "אִיתָא": "יש" } ] }"#;
    const ACRONYMS: &str = r#"{ "רמב\"ם": ["רבי משה בן מיימון"] }"#;

    fn file(json: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(json.as_bytes()).unwrap();
        file
    }

    fn path_input(file: &tempfile::NamedTempFile) -> SearchLexiconInput {
        SearchLexiconInput {
            path: file.path().to_string_lossy().into_owned(),
            bytes: None,
        }
    }

    fn missing() -> SearchLexiconInput {
        SearchLexiconInput {
            path: "/no/such/dictionary.json".to_owned(),
            bytes: None,
        }
    }

    /// The dictionary epoch inside `search_snapshot()`; the other parts are process-wide.
    fn dictionary_epoch(engine: &SearchEngine) -> String {
        engine
            .search_snapshot()
            .split(':')
            .nth(2)
            .unwrap()
            .to_owned()
    }

    const UNCHANGED: SearchLexiconsStatus = SearchLexiconsStatus {
        translation: None,
        acronyms: None,
    };

    fn retired(prepared: &PreparedSearchLexicons) -> (bool, bool) {
        let retired = prepared.retired.lock().unwrap();
        (retired.0.is_some(), retired.1.is_some())
    }

    fn engine() -> (SearchEngine, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().unwrap();
        (SearchEngine::new(dir.path().to_str().unwrap()), dir)
    }

    #[test]
    fn install_swaps_both_dictionaries_once_and_a_second_install_is_a_noop() {
        let (mut engine, _dir) = engine();
        let acronyms = file(ACRONYMS);
        let before = dictionary_epoch(&engine);
        let prepared = prepare_search_lexicons(
            Some(SearchLexiconInput {
                path: "dictionary.json".to_owned(),
                bytes: Some(TRANSLATION.as_bytes().to_vec()),
            }),
            Some(path_input(&acronyms)),
        );

        let status = engine.install_search_lexicons(&prepared);
        assert_eq!(
            status,
            SearchLexiconsStatus {
                translation: Some(true),
                acronyms: Some(true)
            }
        );
        assert!(engine.has_translation_dictionary() && engine.has_acronyms_dictionary());
        let installed = dictionary_epoch(&engine);
        assert_ne!(installed, before);

        assert_eq!(engine.install_search_lexicons(&prepared), UNCHANGED);
        assert_eq!(dictionary_epoch(&engine), installed);
        assert!(engine.has_translation_dictionary() && engine.has_acronyms_dictionary());
    }

    #[test]
    fn a_failed_dictionary_clears_only_itself() {
        let (mut engine, _dir) = engine();
        let (translation, acronyms) = (file(TRANSLATION), file(ACRONYMS));
        engine.install_search_lexicons(&prepare_search_lexicons(
            Some(path_input(&translation)),
            Some(path_input(&acronyms)),
        ));
        let before = dictionary_epoch(&engine);

        let prepared = prepare_search_lexicons(Some(missing()), None);
        let status = engine.install_search_lexicons(&prepared);
        // The replaced dictionary is freed with the handle, off the engine lock.
        assert_eq!(retired(&prepared), (true, false));
        assert_eq!(
            status,
            SearchLexiconsStatus {
                translation: Some(false),
                acronyms: None
            }
        );
        assert!(!engine.has_translation_dictionary());
        assert!(engine.has_acronyms_dictionary());
        assert_ne!(dictionary_epoch(&engine), before);

        let garbage = SearchLexiconInput {
            path: "search_acronyms.json".to_owned(),
            bytes: Some(b"not json".to_vec()),
        };
        let status = engine.install_search_lexicons(&prepare_search_lexicons(None, Some(garbage)));
        assert_eq!(status.acronyms, Some(false));
        assert!(!engine.has_acronyms_dictionary());
    }

    #[test]
    fn an_empty_prepare_changes_nothing() {
        let (mut engine, _dir) = engine();
        let before = dictionary_epoch(&engine);
        let status = engine.install_search_lexicons(&prepare_search_lexicons(None, None));
        assert_eq!(status, UNCHANGED);
        assert_eq!(dictionary_epoch(&engine), before);
    }

    #[test]
    fn path_setters_keep_their_results_and_epoch_bumps() {
        let (mut engine, _dir) = engine();
        let (translation, acronyms) = (file(TRANSLATION), file(ACRONYMS));
        let path = |file: &tempfile::NamedTempFile| file.path().to_string_lossy().into_owned();

        assert!(engine.set_acronyms_dictionary_path(path(&acronyms)));
        assert!(engine.set_translation_dictionary_path(path(&translation)));
        assert!(engine.has_translation_dictionary() && engine.has_acronyms_dictionary());

        // A failed load still bumps the epoch and clears only its own dictionary.
        let before = dictionary_epoch(&engine);
        assert!(!engine.set_translation_dictionary_path(missing().path));
        assert_ne!(dictionary_epoch(&engine), before);
        assert!(!engine.has_translation_dictionary());
        assert!(engine.has_acronyms_dictionary());

        let before = dictionary_epoch(&engine);
        assert!(!engine.set_acronyms_dictionary_path(missing().path));
        assert_ne!(dictionary_epoch(&engine), before);
        assert!(!engine.has_acronyms_dictionary());
    }
}
