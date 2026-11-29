import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:otzaria_search_engine/otzaria_search_engine.dart';

import 'native_library.dart';

Future<void> main() async {
  final nativeSkip = await initNativeEngine();
  final semanticSkip = nativeSkip ?? await semanticSidecarSkipReason();

  for (final withSemantic in [false, true]) {
    test('generation order crosses FFI before paging '
        '(${withSemantic ? 'hybrid' : 'lexical fallback'})', () async {
      final root = Directory.systemTemp.createTempSync('semantic_order_ffi');
      final engine = await SearchEngine.newInstance(
        path: (Directory('${root.path}/index')..createSync()).path,
      );
      final token = SemanticCancellationToken();
      try {
        const bookCount = 12;
        const query = 'הלכה שבת';
        final books = <SemanticBookInput>[];
        final orders = <BookOrderEntry>[];
        for (var book = 0; book < bookCount; book++) {
          final path = '/books/order-$book.txt';
          final lines = <SemanticBookLineInput>[];
          for (var line = 0; line < 2; line++) {
            final text =
                '$query ${List.filled(book * 3 + line, 'פירוש').join(' ')}';
            await engine.addDocument(
              ordinal: line,
              title: 'ספר $book',
              reference: 'סימן ${line + 1}',
              topics: '/ספרים',
              text: text,
              segment: BigInt.from(line),
              isPdf: false,
              filePath: path,
              sectionOrdinal: line,
            );
            final id = (BigInt.from(book + 1) << 32) + BigInt.from(line + 1);
            lines.add(
              SemanticBookLineInput(
                lineId: id,
                sectionId: id,
                text: text,
                lineHash: id,
                reference: 'סימן ${line + 1}',
                segment: BigInt.from(line),
              ),
            );
          }
          books.add(
            SemanticBookInput(
              sourceBookKey: path,
              title: 'ספר $book',
              contentFingerprint: BigInt.from(book + 1),
              isPdf: false,
              topics: '/ספרים',
              extraFacets: const [],
              lines: lines,
            ),
          );
          orders.add(
            BookOrderEntry(
              filePath: path,
              catalogueOrder: book,
              generationOrder: (bookCount - 1 - book) ~/ 2,
            ),
          );
        }
        await engine.commit();
        await engine.setBookOrder(entries: orders);
        if (withSemantic) {
          final model = writeStubOnnxPackage(Directory('${root.path}/model'));
          await engine.configureSemantic(
            config: stubOnnxConfig(
              rootDir: '${root.path}/semantic',
              modelPath: model.path,
              modelId: 'order-ffi',
            ),
          );
          final indexed = await engine.semanticIndexBooks(books: books);
          expect(indexed.booksIndexed, bookCount);
        }

        Future<SemanticSearchResponse> search({
          ResultsOrder? order,
          int offset = 0,
          required String session,
        }) => engine.searchSemantic(
          query: query,
          facets: const [],
          limit: 3,
          offset: offset,
          lexicalMode: SemanticLexicalMode.exact,
          fuzzyMaxDistance: 0,
          retrievalMode: SemanticRetrievalMode.hybrid,
          matchNikud: false,
          matchTaamim: false,
          paginationSessionId: session,
          order: order,
          cancellation: token,
        );

        // Both None and Some(Relevance) must retain the old default contract.
        final implicit = await search(session: 'implicit');
        final relevance = await search(
          order: ResultsOrder.relevance,
          session: 'relevance',
        );
        expect(
          implicit.results.map((hit) => hit.id),
          relevance.results.map((hit) => hit.id),
        );

        orders.sort((a, b) {
          final era = a.generationOrder.compareTo(b.generationOrder);
          return era != 0 ? era : a.catalogueOrder.compareTo(b.catalogueOrder);
        });
        final expected = [
          for (final book in orders)
            for (final line in [1, 2])
              (BigInt.from(book.catalogueOrder + 1) << 32) + BigInt.from(line),
        ];
        final received = <BigInt>[];
        for (var offset = 0; offset < expected.length; offset += 3) {
          final page = await search(
            order: ResultsOrder.generation,
            offset: offset,
            session: 'generation',
          );
          expect(page.semanticAvailable, withSemantic);
          expect(page.candidateWindowTruncated, isFalse);
          expect(page.totalCount, expected.length);
          expect(
            page.results.map((hit) => hit.id),
            expected.skip(offset).take(3),
          );
          expect(page.hasMore, offset + 3 < expected.length);
          received.addAll(page.results.map((hit) => hit.id));
        }
        expect(received, expected);
        expect(received.toSet(), hasLength(expected.length));
        expect(
          relevance.results.map((hit) => hit.id),
          isNot(expected.take(3)),
          reason: 'The earliest era must not already be the relevance page.',
        );
      } finally {
        token.dispose();
        engine.dispose();
        try {
          root.deleteSync(recursive: true);
        } on FileSystemException {
          // Windows can retain mmapped files until the native worker is freed.
        }
      }
    }, skip: (withSemantic ? semanticSkip : nativeSkip) ?? false);
  }
}
