import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:otzaria_search_engine/otzaria_search_engine.dart';

import 'native_library.dart';

Future<void> main() async {
  final nativeSkip = await initNativeEngine();
  final semanticSkip = nativeSkip ?? await semanticSidecarSkipReason();

  test('cancelled regex stream ignores invalid ranges', () async {
    final root = Directory.systemTemp.createTempSync('cancelled_regex_range');
    final engine = await SearchEngine.newInstance(path: root.path);
    final token = UserRegexCancellationToken()..cancel();
    try {
      for (final pattern in [r'/מחט/', r'/מחט\s+שבת/']) {
        final updates = await engine
            .searchUserRegexStream(
              raw: pattern,
              facets: const [],
              limit: 10,
              offset: 0,
              order: ResultsOrder.catalogue,
              chunkSize: 1,
              cancellation: token,
              lineRanges: const [
                BookLineRange(filePath: 'id:7', start: 3, end: 2),
              ],
            )
            .toList();
        expect(updates, isNotEmpty);
        expect(updates.last.cancelled, isTrue);
        expect(updates.expand((update) => update.results), isEmpty);
      }
    } finally {
      token.dispose();
      engine.dispose();
      root.deleteSync(recursive: true);
    }
  }, skip: nativeSkip);

  for (final hybrid in [false, true]) {
    test(
      'heading range crosses FFI before counts and pages ($hybrid)',
      () async {
        final root = Directory.systemTemp.createTempSync('heading_ranges_ffi');
        final engine = await SearchEngine.newInstance(
          path: (Directory('${root.path}/index')..createSync()).path,
        );
        final cancellation = SemanticCancellationToken();
        try {
          final books = <SemanticBookInput>[];
          for (var book = 0; book < 2; book++) {
            final lines = <SemanticBookLineInput>[];
            for (var line = 0; line < 8; line++) {
              final text = 'הלכה שבת ספר $book סימן $line';
              await engine.addDocument(
                ordinal: line,
                title: 'ספר $book',
                reference: 'סימן $line',
                topics: '/ספרים',
                text: text,
                segment: BigInt.from(line),
                isPdf: false,
                filePath: '/books/$book.txt',
                sectionOrdinal: line,
              );
              final id = (BigInt.from(book + 1) << 32) + BigInt.from(line + 1);
              lines.add(
                SemanticBookLineInput(
                  lineId: id,
                  sectionId: id,
                  text: text,
                  lineHash: id,
                  reference: 'סימן $line',
                  segment: BigInt.from(line),
                ),
              );
            }
            books.add(
              SemanticBookInput(
                sourceBookKey: '/books/$book.txt',
                title: 'ספר $book',
                contentFingerprint: BigInt.from(book + 1),
                isPdf: false,
                topics: '/ספרים',
                extraFacets: const [],
                lines: lines,
              ),
            );
          }
          await engine.commit();
          if (hybrid) {
            final model = writeStubOnnxPackage(Directory('${root.path}/model'));
            await engine.configureSemantic(
              config: stubOnnxConfig(
                rootDir: '${root.path}/semantic',
                modelPath: model.path,
                modelId: 'heading-ranges-ffi',
              ),
            );
            expect(
              (await engine.semanticIndexBooks(books: books)).booksIndexed,
              2,
            );
          }
          const ranges = [
            BookLineRange(filePath: '/books/1.txt', start: 5, end: 8),
          ];
          final events = await engine
              .searchExactStreamWithCounts(
                query: 'הלכה שבת',
                facets: const [],
                limit: 2,
                offset: 0,
                order: ResultsOrder.catalogue,
                matchNikud: false,
                matchTaamim: false,
                chunkSize: 1,
                lineRanges: ranges,
              )
              .toList();
          expect(events.first.totalCount, 3);
          expect(events.first.bookCounts, {'/books/1.txt': 3});
          final first = events.expand((event) => event.results).toList();
          expect(first.map((hit) => hit.segment.toInt()), [5, 6]);
          final next = await engine.searchExact(
            query: 'הלכה שבת',
            facets: const [],
            limit: 2,
            offset: 2,
            order: ResultsOrder.catalogue,
            matchNikud: false,
            matchTaamim: false,
            lineRanges: ranges,
          );
          expect(next.map((hit) => hit.segment.toInt()), [7]);
          expect(
            await engine.countExact(
              query: 'הלכה שבת',
              facets: const [],
              matchNikud: false,
              matchTaamim: false,
            ),
            16,
          );
          expect(
            await engine.countExact(
              query: 'הלכה שבת',
              facets: const [],
              matchNikud: false,
              matchTaamim: false,
              lineRanges: const [],
            ),
            16,
          );
          final semantic = await engine.searchSemantic(
            query: 'הלכה שבת',
            facets: const [],
            limit: 20,
            offset: 0,
            lexicalMode: SemanticLexicalMode.exact,
            fuzzyMaxDistance: 0,
            retrievalMode: SemanticRetrievalMode.hybrid,
            matchNikud: false,
            matchTaamim: false,
            cancellation: cancellation,
            lineRanges: ranges,
          );
          expect(semantic.results, isNotEmpty);
          expect(
            semantic.results.every(
              (hit) =>
                  hit.filePath == '/books/1.txt' &&
                  hit.segment >= BigInt.from(5) &&
                  hit.segment < BigInt.from(8),
            ),
            isTrue,
          );
          expect(semantic.lexicalTotalCount, 3);
          expect(semantic.semanticAvailable, hybrid);
        } finally {
          cancellation.dispose();
          engine.dispose();
          root.deleteSync(recursive: true);
        }
      },
      skip: hybrid ? semanticSkip : nativeSkip,
    );
  }
}
