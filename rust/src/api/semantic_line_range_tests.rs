mod line_ranges {
    use super::*;

    // Even InIndex fixtures snapshot the process-global line-source epoch. They
    // must participate in the same isolation as SQLite source tests; otherwise
    // an unrelated reset correctly invalidates a range plan in mid-query.
    fn isolated_sources() -> std::sync::MutexGuard<'static, ()> {
        let guard = crate::line_source::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::line_source::reset_for_tests();
        guard
    }

    fn range(book: &str, start: u32, end: Option<u32>) -> BookLineRange {
        BookLineRange {
            file_path: book.into(),
            start,
            end,
        }
    }

    fn page(
        engine: &SearchEngine,
        query: &str,
        ranges: Vec<BookLineRange>,
        facets: Vec<String>,
        limit: u32,
        offset: u32,
    ) -> Result<SemanticSearchResponse, SemanticError> {
        engine.search_semantic_ordered(
            query.into(),
            facets,
            limit,
            offset,
            SemanticLexicalMode::Exact,
            0,
            SemanticRetrievalMode::SemanticOnly,
            None,
            false,
            false,
            None,
            None,
            Some("line-ranges".into()),
            Some(ResultsOrder::Catalogue),
            &SemanticCancellationToken::new(),
            Some(ranges),
        )
    }

    fn rows(response: &SemanticSearchResponse) -> Vec<(&str, u64)> {
        assert!(
            response.semantic_available,
            "{:?}",
            response.fallback_reason
        );
        assert!(
            response.fallback_kind.is_none(),
            "{:?}",
            response.fallback_reason
        );
        response
            .results
            .iter()
            .map(|result| {
                assert!(result.semantic_score.is_some());
                (result.file_path.as_str(), result.segment)
            })
            .collect()
    }

    #[test]
    fn heading_range_finds_a_book_beyond_the_vector_record_hint_cap() {
        let _sources = isolated_sources();
        let dir = TempDir::new().unwrap();
        let names: Vec<_> = (0..40).map(|n| format!("db:official:{n:02}")).collect();
        let books: Vec<_> = names
            .iter()
            .map(|name| (name.as_str(), PROBE.to_string()))
            .collect();
        let engine = open(&dir, built_of_books(&dir, false, &books));
        let selected = names.last().unwrap();
        let response = page(
            &engine,
            PROBE,
            vec![range(selected, 0, Some(1))],
            vec![],
            10,
            0,
        )
        .unwrap();
        assert_eq!(rows(&response), [(selected.as_str(), 0)]);
        assert_eq!(response.total_count, 1);
        assert!(!response.has_more);
    }

    #[test]
    fn heading_range_is_applied_before_the_repeated_line_cap_and_pagination() {
        let _sources = isolated_sources();
        for without_column in [false, true] {
            let dir = TempDir::new().unwrap();
            let engine = open(
                &dir,
                built_of(&dir, without_column, vec![PROBE; 100].join("\n")),
            );
            let selected = vec![range(BOOK, 80, Some(90))];
            let first = page(&engine, PROBE, selected.clone(), vec![], 2, 0).unwrap();
            assert_eq!(rows(&first), [(BOOK, 80), (BOOK, 81)]);
            assert_eq!(first.total_count, 10);
            assert!(first.has_more);
            let third = page(&engine, PROBE, selected, vec![], 2, 4).unwrap();
            assert_eq!(rows(&third), [(BOOK, 84), (BOOK, 85)]);
            let changed =
                page(&engine, PROBE, vec![range(BOOK, 5, Some(6))], vec![], 2, 0).unwrap();
            assert_eq!(rows(&changed), [(BOOK, 5)]);
            let excluded = page(
                &engine,
                PROBE,
                vec![range(BOOK, 80, Some(90))],
                vec!["/absent".into()],
                2,
                0,
            )
            .unwrap();
            assert!(rows(&excluded).is_empty());
        }
    }

    #[test]
    fn heading_range_finds_a_copy_added_after_the_official_set_was_built() {
        let _sources = isolated_sources();
        for without_column in [false, true] {
            let dir = TempDir::new().unwrap();
            let mut engine = open(&dir, built_of(&dir, without_column, PROBE.to_string()));
            let selected = vec![range(OTHER, 1, Some(2))];
            assert!(
                rows(&page(&engine, PROBE, selected.clone(), vec![], 10, 0).unwrap()).is_empty()
            );
            add_copy(&mut engine, OTHER, 1);
            let response = page(&engine, PROBE, selected, vec![], 10, 0).unwrap();
            assert_eq!(rows(&response), [(OTHER, 1)]);
        }
    }

    #[test]
    fn heading_range_finds_an_inner_window_when_its_primary_copy_is_outside() {
        let _sources = isolated_sources();
        let long = long_line();
        let piece = window_piece(&long, 2);
        for without_column in [false, true] {
            let dir = TempDir::new().unwrap();
            let engine = open(
                &dir,
                built_of_books(
                    &dir,
                    without_column,
                    &[(BOOK, piece.clone()), (OTHER, long.clone())],
                ),
            );
            let response = page(
                &engine,
                &piece,
                vec![range(OTHER, 0, Some(1))],
                vec![],
                10,
                0,
            )
            .unwrap();
            assert_eq!(rows(&response), [(OTHER, 0)]);
            assert_eq!(response.results[0].matched_window, 2);
        }
    }

    #[test]
    fn failed_heading_range_plan_never_returns_unfiltered_semantic_candidates() {
        let _sources = isolated_sources();
        let dir = TempDir::new().unwrap();
        let engine = opened(&dir);
        let selected = vec![range(BOOK, 0, Some(1))];
        crate::semantic_resolver::FAIL_PLANS.with(|flag| flag.set(true));
        let failed = page(&engine, PROBE, selected.clone(), vec![], 10, 0);
        crate::semantic_resolver::FAIL_PLANS.with(|flag| flag.set(false));
        let failed = failed
            .err()
            .expect("range planning failure must fail closed");
        assert_eq!(failed.kind, SemanticErrorKind::Internal);
        assert!(failed.message.contains("could not be planned"));
        let healthy = page(&engine, PROBE, selected, vec![], 10, 0).unwrap();
        assert!(healthy.semantic_available);
        assert!(healthy.results.iter().all(|result| result.segment == 0));
    }

    #[test]
    fn cancelled_or_over_budget_range_plan_is_not_reused_as_complete() {
        let _sources = isolated_sources();
        let dir = TempDir::new().unwrap();
        let engine = opened(&dir);
        let selected = vec![range(BOOK, 0, None)];
        crate::semantic_resolver::CANCEL_LOOKUPS.with(|flag| flag.set(true));
        let cancelled = page(&engine, PROBE, selected.clone(), vec![], 10, 0);
        crate::semantic_resolver::CANCEL_LOOKUPS.with(|flag| flag.set(false));
        assert!(matches!(
            cancelled,
            Err(SemanticError {
                kind: SemanticErrorKind::Cancelled,
                ..
            })
        ));
        let old = crate::semantic_resolver::LIBRARY_CAP.with(|cap| cap.replace(1));
        let capped = page(&engine, PROBE, selected.clone(), vec![], 10, 0);
        crate::semantic_resolver::LIBRARY_CAP.with(|cap| cap.set(old));
        let capped = capped.err().expect("range budget must fail closed");
        assert_eq!(capped.kind, SemanticErrorKind::Internal);
        assert!(capped.message.contains("budget"));
        let healthy = page(&engine, PROBE, selected, vec![], 10, 0).unwrap();
        assert!(healthy.semantic_available, "{:?}", healthy.fallback_reason);
        assert!(rows(&healthy).contains(&(BOOK, 1)));
    }

    #[test]
    fn heading_range_resolves_an_alias_beyond_all_stored_occurrence_hints() {
        let _sources = isolated_sources();
        use otzaria_semantic_search::semantic::chunk_key::ChunkKey;
        use otzaria_semantic_search::semantic::chunker::Chunker;
        use otzaria_semantic_search::semantic::oxv::occurrence::{Occurrence, ALIAS_WINDOW};
        use otzaria_semantic_search::semantic::oxv::reader::Segment;
        use otzaria_semantic_search::semantic::oxv::writer::{SegmentBuilder, SegmentSpec};
        use otzaria_semantic_search::semantic::segment_set::ReleaseManifest;
        use sha2::{Digest, Sha256};

        let block = [
            "השורה הראשונה של הספר כולו",
            "השורה השנייה של הספר כולו",
            "שורה ארוכה דיה לעמוד לבדה בספר",
            "קצרה מאד",
            "עוד שורה ארוכה שאחריה בספר",
            "והאחרונה שבשורות הספר כולו",
        ];
        let lines = [block, block].concat();
        let chunker = Chunker::new(production_chunking()).unwrap();
        let refs: Vec<_> = lines
            .iter()
            .map(|text| LineRef { text, section: 0 })
            .collect();
        let owner = ChunkKey::of(&chunker.embedded_text(&refs, 2).unwrap()).narrowed();
        let alias = ChunkKey::of(&chunker.embedded_text(&refs, 3).unwrap()).narrowed();
        assert_eq!(
            alias,
            ChunkKey::of(&chunker.embedded_text(&refs, 9).unwrap()).narrowed()
        );

        for without_column in [false, true] {
            let dir = TempDir::new().unwrap();
            let mut built = built_of(&dir, without_column, lines.join("\n"));
            let path = built.package.join(SEGMENT_FILENAME);
            let source = Segment::open(&path).unwrap();
            let slot = (0..source.slot_count())
                .find(|&slot| source.key(slot).same_text(owner))
                .unwrap();
            let vector = source.vector(slot).to_vec();
            let scale = source.vector_scale(slot);
            let codec = source.codec().clone();
            drop(source);
            let old: ReleaseManifest = serde_json::from_str(
                &fs::read_to_string(built.package.join(RELEASE_MANIFEST_FILENAME)).unwrap(),
            )
            .unwrap();
            // A format-3 alias package: the vector and both hints name only the
            // first block. The live selected alias is in the second block.
            built.identity.store.store_format_version = 3;
            let mut builder = SegmentBuilder::new(
                SegmentSpec {
                    kind: old.kind,
                    identity_digest: built.identity.identity_digest(),
                    from_library_version: old.from_library_version,
                    to_library_version: old.to_library_version,
                    library_release_tag: old.library_release_tag.clone(),
                },
                codec,
            );
            builder.set_format_version(3).unwrap();
            builder.add_book(BOOK, &[(owner, 2)], &[], &[]).unwrap();
            builder
                .add_occurrences(
                    BOOK,
                    &[
                        Occurrence {
                            key: owner,
                            book: 0,
                            hint: 2,
                            anchor: owner,
                            window: 0,
                        },
                        Occurrence {
                            key: owner,
                            book: 0,
                            hint: 3,
                            anchor: alias,
                            window: ALIAS_WINDOW,
                        },
                    ],
                )
                .unwrap();
            let codec_digest = builder.codec().params_sha256();
            fs::remove_file(&path).unwrap();
            let mut sink = builder.write(&path).unwrap();
            sink.push_encoded(&vector, scale).unwrap();
            let written = sink.finish().unwrap();
            let manifest = ReleaseManifest::for_segment(
                &written,
                &built.identity,
                codec_digest,
                old.provenance,
                old.created_at,
            );
            let json = manifest.to_json();
            fs::write(built.package.join(RELEASE_MANIFEST_FILENAME), &json).unwrap();
            built.manifest_sha256 = format!("{:x}", Sha256::digest(json.as_bytes()));
            let vectors = dir.path().join("vectors");
            let cancel = CancellationToken::new();
            install_package(
                &vectors,
                &InstallSource {
                    segment: &path,
                    manifest_json: &json,
                },
                &InstallExpectation {
                    identity: built.identity.clone(),
                    published_manifest_sha256: Some(built.manifest_sha256.clone()),
                    update_from_identity_digest: None,
                },
                &cancel,
            )
            .unwrap();
            let generation = otzaria_semantic_search::semantic::segment_set::info(&vectors)
                .unwrap()
                .unwrap()
                .generation;
            let view = crate::semantic_moves::SetView::open(&vectors, generation)
                .unwrap()
                .unwrap();
            let cache = std::sync::Mutex::default();
            let mut resolver = crate::semantic_resolver::LiveResolver::new(
                built.engine.index_reader.searcher(),
                built.engine.chunk_key_field,
                &cache,
            )
            .unwrap();
            let filters = SidecarSearchFilters {
                line_ranges: Some(vec![
                    otzaria_semantic_search::semantic::types::BookLineRange {
                        file_path: BOOK.into(),
                        start: 9,
                        end: Some(10),
                    },
                ]),
                ..Default::default()
            };
            use otzaria_semantic_search::semantic::resolve::{
                CandidateResolver, RecordRef, VectorHit,
            };
            resolver.plan(&filters, &view, &cancel).unwrap();
            let selected = resolver
                .selected_slots(Some(&filters), generation, &cancel)
                .unwrap()
                .unwrap();
            assert_eq!(selected.len(), 1);
            assert_eq!(selected[0].slot.key, owner);
            assert_eq!(selected[0].window, ALIAS_WINDOW);
            // Exercise the live resolver on a real format-3 set without changing
            // the public artifact loader's format contract for the test model.
            let hit = VectorHit {
                score: 1.0,
                window_penalty: 0.04,
                applied_penalty: 0.0,
                key: selected[0].slot.key,
                seg: selected[0].slot.seg,
                slot: selected[0].slot.slot,
                window: ALIAS_WINDOW,
                records: vec![
                    RecordRef {
                        book: BOOK.into(),
                        hint: 2,
                        window: 0,
                        anchor: None,
                    },
                    RecordRef {
                        book: BOOK.into(),
                        hint: 3,
                        window: ALIAS_WINDOW,
                        anchor: Some(alias),
                    },
                ],
            };
            let found = resolver.resolve(&[hit], Some(&filters), &cancel).unwrap();
            assert_eq!(
                found
                    .iter()
                    .map(|line| (line.file_path.as_str(), line.segment, line.window))
                    .collect::<Vec<_>>(),
                [(BOOK, 9, ALIAS_WINDOW)]
            );
            assert!(resolver
                .selected_slots(Some(&filters), generation + 1, &cancel)
                .is_err());
        }
    }

    #[test]
    fn heading_range_plan_still_rejects_a_real_line_source_epoch_change() {
        use otzaria_semantic_search::semantic::resolve::CandidateResolver;

        let _sources = isolated_sources();
        let dir = TempDir::new().unwrap();
        let engine = opened(&dir);
        let vectors = dir.path().join("vectors");
        let generation = otzaria_semantic_search::semantic::segment_set::info(&vectors)
            .unwrap()
            .unwrap()
            .generation;
        let view = crate::semantic_moves::SetView::open(&vectors, generation)
            .unwrap()
            .unwrap();
        let filters = SidecarSearchFilters {
            line_ranges: Some(vec![
                otzaria_semantic_search::semantic::types::BookLineRange {
                    file_path: BOOK.into(),
                    start: 0,
                    end: Some(2),
                },
            ]),
            ..Default::default()
        };
        let cache = std::sync::Mutex::default();
        let mut resolver = crate::semantic_resolver::LiveResolver::new(
            engine.index_reader.searcher(),
            engine.chunk_key_field,
            &cache,
        )
        .unwrap();
        resolver.share_keys(crate::line_source::query_cache_generation());
        let cancel = CancellationToken::new();
        crate::line_source::reset_for_tests();
        let stale = resolver
            .plan(&filters, &view, &cancel)
            .err()
            .expect("a changed source generation must reject range planning");
        assert!(stale.to_string().contains("changed before planning"));

        resolver.share_keys(crate::line_source::query_cache_generation());
        resolver.plan(&filters, &view, &cancel).unwrap();
        assert!(!resolver
            .selected_slots(Some(&filters), generation, &cancel)
            .unwrap()
            .unwrap()
            .is_empty());
        crate::line_source::reset_for_tests();
        let stale = resolver
            .selected_slots(Some(&filters), generation, &cancel)
            .unwrap_err();
        assert!(stale.to_string().contains("changed while searching"));
    }
}
