import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:otzaria_search_engine/otzaria_search_engine.dart';

import 'native_library.dart';

Future<void> main() async {
  final skipReason = await initNativeEngine();

  group('source-bold search across FFI', () {
    late Directory directory;
    late SearchEngine engine;

    setUp(() async {
      directory = Directory.systemTemp.createTempSync('otzaria_bold_ffi');
      engine = await SearchEngine.newInstance(path: directory.path);
      await engine.addTextBook(
        title: 'בדיקת הדגשה',
        topics: '/בדיקות',
        filePath: '/bold.txt',
        text:
            'אור עולם\n<h2>אור עולם</h2>\n'
            '😀 אור רגיל <b>אור עולם</b>\n'
            '<b>אור</b> טקסט <b>עולם</b>\n<b>אור</b> <b>עולם</b>',
        textStorage: TextStorage.inIndex,
      );
      await engine.commit();
    });

    tearDown(() async {
      engine.dispose();
      try {
        await directory.delete(recursive: true);
      } on FileSystemException {
        // Windows may retain a mapped segment until its native handle is dropped.
      }
    });

    Future<SearchPageResult> page({bool? boldOnly, int offset = 0}) =>
        engine.searchAndCountExact(
          query: 'אור עולם',
          facets: const [],
          limit: 10,
          offset: offset,
          order: ResultsOrder.catalogue,
          matchNikud: false,
          matchTaamim: false,
          boldOnly: boldOnly,
        );

    test('omitted and explicit request scopes remain independent', () async {
      expect(await engine.supportsBoldTextSearch(), isTrue);
      final original = await engine.searchAndCountExact(
        query: 'אור עולם',
        facets: const [],
        limit: 10,
        offset: 0,
        order: ResultsOrder.catalogue,
        matchNikud: false,
        matchTaamim: false,
      );
      expect(original.totalCount, 4);
      final pages = await Future.wait([
        page(boldOnly: true),
        page(),
        page(boldOnly: false),
      ]);
      expect(pages.map((value) => value.totalCount), [3, 4, 4]);
      expect(pages.first.results.map((value) => value.segment.toInt()), [
        1,
        2,
        4,
      ]);
      expect(
        pages.first.results[1].text,
        startsWith('😀 אור רגיל <font color=red>אור</font>'),
      );
    });

    test('stream counts and pages are restricted before collection', () async {
      final updates = await engine
          .searchExactStreamWithCounts(
            query: 'אור עולם',
            facets: const [],
            limit: 1,
            offset: 1,
            order: ResultsOrder.catalogue,
            matchNikud: false,
            matchTaamim: false,
            chunkSize: 1,
            boldOnly: true,
          )
          .toList();
      expect(
        updates.map((value) => value.totalCount).whereType<int>().single,
        3,
      );
      expect(
        updates
            .map((value) => value.bookCounts)
            .whereType<Map<String, int>>()
            .single,
        {'/bold.txt': 3},
      );
      expect(
        updates.expand((value) => value.results).single.segment,
        BigInt.from(2),
      );
    });

    test('advanced distance and fuzzy count use the same bold field', () async {
      final advanced = await engine.searchAndCountAdvanced(
        query: 'אור עולם',
        negativeQuery: '',
        facets: const [],
        limit: 10,
        offset: 0,
        distance: 1,
        negativeDistance: 0,
        customSpacing: const {},
        negativeCustomSpacing: const {},
        alternativeWords: const {},
        negativeAlternativeWords: const {},
        searchOptions: const {},
        negativeSearchOptions: const {},
        order: ResultsOrder.catalogue,
        matchNikud: false,
        matchTaamim: false,
        scope: SearchScope.wordDistance,
        negativeScope: SearchScope.wordDistance,
        boldOnly: true,
      );
      expect(advanced.totalCount, 4);
      expect(
        await engine.countFuzzy(
          query: 'אור עולם',
          facets: const [],
          maxDistance: 0,
          matchNikud: false,
          matchTaamim: false,
          boldOnly: true,
        ),
        4,
      );
    });

    test(
      'regex finds the later bold occurrence with original UTF-16 offsets',
      () async {
        final cancellation = UserRegexCancellationToken();
        try {
          final count = await engine.countUserRegex(
            raw: r'/אור\b.*עולם/',
            facets: const [],
            cancellation: cancellation,
            boldOnly: true,
          );
          expect(count.count, 3);
          final updates = await engine
              .searchUserRegexStream(
                raw: r'/אור\s+עולם$/',
                facets: const [],
                limit: 1,
                offset: 1,
                order: ResultsOrder.catalogue,
                chunkSize: 1,
                cancellation: cancellation,
                boldOnly: true,
              )
              .toList();
          final row = updates.firstWhere((value) => value.results.isNotEmpty);
          expect(row.results.single.segment, BigInt.from(2));
          expect(
            row.matchRanges.single.ranges.single.start,
            '😀 אור רגיל '.length,
          );
          expect(
            row.results.single.text,
            contains('רגיל <font color=red>אור עולם</font>'),
          );
          expect(updates.last.totalCount, 3);
        } finally {
          cancellation.dispose();
        }
      },
    );

    test('reopening preserves the capability and emphasized data', () async {
      await engine.closeIndexWriter();
      engine.dispose();
      engine = await SearchEngine.newInstance(path: directory.path);
      expect(await engine.supportsBoldTextSearch(), isTrue);
      expect((await page(boldOnly: true)).totalCount, 3);
      expect((await page()).totalCount, 4);
    });

    test('reader matchers retain bold source scope and HTML offsets', () async {
      final pattern = await engine.generateIndexFuzzyHighlightPattern(
        query: 'אור',
        maxDistance: 0,
        boldOnly: true,
      );
      final matcher = pattern!.matcher!;
      const data = '😀 אור רגיל <b>אור עולם</b>';
      final matches = matcher.findMatchesInBold(
        data: data,
        requireTokenBoundaries: const [],
      );
      expect(matches, hasLength(1));
      expect(matches.single.start, '😀 אור רגיל <b>'.length);
      expect(
        matcher.findMatches(data: data, requireTokenBoundaries: const []),
        hasLength(2),
      );
      final regex = prepareUserRegexMatcher(raw: r'/אור\b.*עולם/')!;
      try {
        final matches = regex.findMatchesInBold(data: data);
        expect(matches, hasLength(1));
        expect(matches.single.start, '😀 אור רגיל <b>'.length);
      } finally {
        regex.dispose();
        matcher.dispose();
      }
    });

    test(
      'reader line ranges retain emphasis opened on a preceding line',
      () async {
        final ranges = await sourceBoldRangesForLines(
          lines: const ['<b>אור', 'עולם</b>', 'רגיל'],
        );
        expect(ranges[2], isEmpty);
        final regex = prepareUserRegexMatcher(raw: r'/עולם$/')!;
        try {
          expect(regex.findMatchesInBold(data: 'עולם</b>'), isEmpty);
          final found = regex.findMatchesInBold(
            data: 'עולם</b>',
            sourceRanges: ranges[1],
          );
          expect(found, hasLength(1));
          expect((found.single.start, found.single.end), (0, 'עולם'.length));
          expect(
            regex.findMatchesInBold(
              data: '<b>עולם</b>',
              sourceRanges: const [],
            ),
            isEmpty,
          );
        } finally {
          regex.dispose();
        }
      },
    );
  }, skip: skipReason ?? false);
}
