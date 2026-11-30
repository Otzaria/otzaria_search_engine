use search_engine::api::search_engine::{ResultsOrder, SearchEngine, SearchScope};
use std::collections::HashMap;
use tempfile::TempDir;

#[test]
fn issue_6102_custom_gap_preserves_search_and_highlight_for_other_pairs() {
    let dir = TempDir::new().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    let documents = [
        ("/books/first.txt", "שלום עולם א ב ג חדש"),
        ("/books/second.txt", "שלום א ב עולם חדש"),
        ("/books/third.txt", "שלום א עולם ב חדש"),
    ];
    for (path, text) in documents {
        engine
            .add_document(0, "ספר", "מקור", "/root", text, 0, false, path, None, None)
            .unwrap();
    }
    engine.commit().unwrap();

    for (distance, custom, expected_path) in
        [(0, "3", "/books/first.txt"), (3, "0", "/books/second.txt")]
    {
        let spacing = HashMap::from([("1-2".to_string(), custom.to_string())]);
        let hits = engine
            .search_advanced(
                "שלום עולם חדש".to_string(),
                String::new(),
                vec![],
                10,
                0,
                distance,
                distance,
                spacing.clone(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                ResultsOrder::Catalogue,
                false,
                false,
                SearchScope::WordDistance,
                SearchScope::WordDistance,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let paths: Vec<_> = hits.iter().map(|hit| hit.file_path.as_str()).collect();
        assert_eq!(
            paths,
            vec![expected_path],
            "distance={distance}, custom={custom}"
        );

        let highlight = engine
            .generate_index_highlight_pattern(
                "שלום עולם חדש".to_string(),
                distance,
                spacing,
                HashMap::new(),
                HashMap::new(),
                None,
                None,
                None,
            )
            .unwrap()
            .unwrap();
        let matcher = highlight.matcher.unwrap();
        for (path, text) in documents {
            assert_eq!(
                !matcher.find_matches(text.to_string(), vec![]).is_empty(),
                path == expected_path,
                "display/search agreement: distance={distance}, custom={custom}, path={path}",
            );
        }
    }
}
