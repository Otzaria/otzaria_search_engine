import 'package:flutter_test/flutter_test.dart';
import 'package:otzaria_search_engine/otzaria_search_engine.dart';

import 'native_library.dart';

/// אימות צד-Dart של `generateHighlightPattern`: התבניות שהמנוע מחזיר
/// חייבות להתקמפל ב-RegExp של Dart ולהתנהג כמו ההדגשה ההיסטורית של
/// אוצריא (סובלנות ניקוד, מרווחים, גבולות מילה, כתיב מלא/חסר).
///
/// דורש build מקומי של המנוע: `cargo build` בתיקיית rust/.
HighlightPattern _pattern(
  String query, {
  int distance = 0,
  Map<String, String> spacing = const {},
  Map<int, List<String>> alternatives = const {},
  Map<String, Map<String, bool>> options = const {},
}) {
  final pattern = generateHighlightPattern(
    query: query,
    distance: distance,
    customSpacing: spacing,
    alternativeWords: alternatives,
    searchOptions: options,
  );
  expect(pattern, isNotNull, reason: 'expected a pattern for "$query"');
  return pattern!;
}

RegExp _compile(String pattern) =>
    RegExp(pattern, caseSensitive: false, unicode: false);

class _PreparedPattern {
  const _PreparedPattern(this.pattern);
  final HighlightPattern pattern;

  List<HighlightMatch> matches(String text) => pattern.matcher!.findMatches(
    data: text,
    requireTokenBoundaries: pattern.wordBoundaryEligible,
  );
  bool hasMatch(String text) => matches(text).isNotEmpty;
  HighlightMatch? firstMatch(String text) => matches(text).firstOrNull;
}

Future<void> main() async {
  final skipReason = await initNativeEngine();

  test('PDF selects complete lines before falling back to the page', () {
    final pattern = _pattern('hello world');
    List<String> words(String text) => [
      for (final match in pattern.matcher!.findPdfWordMatches(
        data: text,
        requireTokenBoundaries: pattern.wordBoundaryEligible,
      ))
        text.substring(match.start, match.end),
    ];

    expect(words('😀 <Hello> world\r\nhello alone'), ['Hello', 'world']);
    expect(words('😀 <Hello>\r\nworld'), ['Hello', 'world']);
    expect(words('Hello alone\nhello again'), isEmpty);
  }, skip: skipReason ?? false);

  test('PDF word threshold counts distinct query words', () {
    final pattern = _pattern('hello hello world');
    const text = 'hello hello\nworld';
    final matches = pattern.matcher!.findPdfWordMatches(
      data: text,
      requireTokenBoundaries: pattern.wordBoundaryEligible,
      wordMatchMode: WordMatchMode.atLeast,
      wordMatchCount: 2,
    );
    expect(matches.map((m) => text.substring(m.start, m.end)), [
      'hello',
      'hello',
      'world',
    ]);
  }, skip: skipReason ?? false);

  group('generateHighlightPattern', () {
    test('מילה בודדת נתפסת בטקסט נקי ובטקסט מנוקד', () {
      final hl = _pattern('כל');
      final regex = _PreparedPattern(hl);
      expect(regex.hasMatch('כל יום טוב'), isTrue);
      expect(regex.hasMatch('הָיָה כָּל הַיּוֹם'), isTrue);
      expect(hl.wordBoundaryEligible, equals([true]));
    });

    test('ביטוי רב-מילים נתפס רק ברצף', () {
      final hl = _pattern('כל היום');
      final regex = _PreparedPattern(hl);
      expect(regex.hasMatch('היה זה כל היום טוב'), isTrue);
      expect(regex.hasMatch('כל הספרים היו שם'), isFalse);
    });

    test('פיסוק ותגי HTML בין מילים אינם שוברים התאמה', () {
      final hl = _pattern('רבי יוחנן הוא', distance: 1);
      final regex = _PreparedPattern(hl);
      expect(regex.hasMatch('רבי יוחנן: הוא אפילו'), isTrue);
      expect(
        _PreparedPattern(
          _pattern('אמר רבי יוחנן'),
        ).hasMatch('אמר <b>רבי</b> יוחנן'),
        isTrue,
      );
    });

    test('תג שבירה בין מילים הוא מפריד — כמו הרווח שהאינדוקס רואה', () {
      // Otzaria/otzaria#949: `<br>` הופך לרווח באינדוקס, ולכן שתי מילים
      // משני צדי מעבר שורה הן טוקנים סמוכים וההדגשה חייבת לתפוס אותן.
      final regex = _PreparedPattern(_pattern('תדע זרעך'));
      expect(regex.hasMatch('תדע<br>זרעך'), isTrue);
      expect(regex.hasMatch('תדע<br/>זרעך'), isTrue);
      expect(regex.hasMatch('תדע</P><P>זרעך'), isTrue, reason: 'אדיש לרישיות');
      // תג inline נשאר שקוף: בלעדיו המילים דבוקות לטוקן אחד — אין התאמה.
      expect(regex.hasMatch('תדע<b>זרעך'), isFalse);
    });

    test('תג sup הוא גבול מילה, ואות תלויה נשארת בתוך המילה', () {
      // תוכן ה-sup (סימן הערה) הוא מילה משלו באינדוקס, ואינו נדבק לשכנותיו.
      const note =
          'גוף<sup class="footnote-marker">א</sup><i class="footnote">הרי זה</i>';
      expect(_PreparedPattern(_pattern('הרי זה')).hasMatch(note), isTrue);
      expect(_PreparedPattern(_pattern('אהרי')).hasMatch(note), isFalse);
      expect(
        _PreparedPattern(_pattern('מנשה')).hasMatch('מְ<sup>נַ</sup>שֶּׁה'),
        isTrue,
      );
    });

    test('תווי כיווניות סביב אות תלויה משמרים התאמה וטווחי UTF16', () {
      final matcher = _PreparedPattern(_pattern('מנשה'));
      for (final word in [
        'מ\u200F<sup>נ</sup>שה',
        'מ<sup>\u200Eנ</sup>שה',
        'מ<sup>נ\u034F</sup>\u2069שה',
        'מ\u2067<b>\u200E<SUB>\u034F<i>נַ\u2069</i></SUB></b>\uFEFFשה',
      ]) {
        final text = '😀 $word';
        final matches = matcher.matches(text);
        expect(matches, hasLength(1), reason: text);
        expect(matches.single.start, 3);
        expect(matches.single.end, text.length);
      }
      for (final text in [
        'מ\u200F<sup class="footnote-marker">נ</sup>שה',
        'מ\u200F<br><sup>נ</sup>שה',
        'מ<sup>נ</sup>\u200F שה',
      ]) {
        expect(matcher.hasMatch(text), isFalse, reason: text);
      }
    });

    test('מרווח מותאם מאפשר מילים ביניים עד הגבול', () {
      final hl = _pattern('כל היום', spacing: {'0-1': '1'});
      final regex = _PreparedPattern(hl);
      expect(regex.hasMatch('היה זה כל דבר היום טוב'), isTrue);
      expect(regex.hasMatch('היה זה כל דבר נוסף היום טוב'), isFalse);
    });

    test('מרווח מותאם מורחב משנה רק את הפער שנבחר', () {
      final hl = _pattern('אמר שמעון לקיש', spacing: {'0-1': '1'});
      final regex = _PreparedPattern(hl);
      expect(regex.hasMatch('אמר רבי שמעון לקיש'), isTrue);
      expect(regex.hasMatch('אמר רבי שמעון בן לקיש'), isFalse);
      expect(regex.hasMatch('אמר רבי אחר שמעון לקיש'), isFalse);
    });

    test('מרווח מותאם מצומצם משאיר את המרחק הכללי בפערים האחרים', () {
      final hl = _pattern('אמר שמעון לקיש', distance: 2, spacing: {'0-1': '0'});
      final regex = _PreparedPattern(hl);
      expect(regex.hasMatch('אמר שמעון בן רבי לקיש'), isTrue);
      expect(regex.hasMatch('אמר רבי שמעון לקיש'), isFalse);
      expect(regex.hasMatch('אמר שמעון בן רבי אחר לקיש'), isFalse);
    });

    test('searchDistance גלובלי מתנהג כמו מרווח מותאם', () {
      final hl = _pattern('פרעה נבון', distance: 1);
      final regex = _PreparedPattern(hl);
      expect(
        regex.hasMatch('וְעַתָּה יֵרֶא פַּרְעֹה אִישׁ נָבוֹן וְחָכָם'),
        isTrue,
      );
    });

    test('מקף בין מילים מנוקדות אינו נבלע לתוך מילה', () {
      final hl = _pattern('עקב אשר שמע אברהם');
      final regex = _PreparedPattern(hl);
      const text = 'עֵ֣קֶב אֲשֶׁר־שָׁמַ֣ע אַבְרָהָ֖ם בְּקֹלִ֑י';
      final match = regex.firstMatch(text);
      expect(match, isNotNull);
      // תבניות המילים מאתרות כל מילה בנפרד בתוך ההתאמה.
      var offset = 0;
      final matched = text.substring(match!.start, match.end);
      for (final wordPattern in hl.wordPatterns) {
        final wordMatch = _compile(
          wordPattern,
        ).firstMatch(matched.substring(offset));
        expect(wordMatch, isNotNull);
        offset += wordMatch!.end;
      }
    });

    test('כתיב מלא/חסר תופס גם את הצורה החסרה', () {
      final hl = _pattern(
        'שלום',
        options: {
          'שלום_0': {'כתיב מלא/חסר': true},
        },
      );
      final regex = _PreparedPattern(hl);
      expect(regex.hasMatch('דרשו שלם בעדה'), isTrue);
      expect(regex.hasMatch('שָׁלוֹם רב'), isTrue);
    });

    test('אפשרות מורפולוגית מבטלת את דרישת גבולות המילה', () {
      final hl = _pattern(
        'אמר',
        options: {
          'אמר_0': {'חלק ממילה': true},
        },
      );
      expect(hl.wordBoundaryEligible, equals([false]));
      expect(_PreparedPattern(hl).hasMatch('ויאמר משה'), isTrue);
    });

    test('מילים חילופיות נתפסות באותו מיקום', () {
      final hl = _pattern(
        'צדיק',
        alternatives: {
          0: ['חכם'],
        },
      );
      final regex = _PreparedPattern(hl);
      expect(regex.hasMatch('איש חָכָם היה'), isTrue);
      expect(regex.hasMatch('איש צַדִּיק היה'), isTrue);
    });

    test('multiword compatibility regex is a safe sentinel on Dart RegExp', () {
      final hl = _pattern(
        'אמר אמר אמר אמר גיטין',
        distance: 30,
        options: {
          for (var i = 0; i < 4; i++) 'אמר_$i': {'קידומות': true},
          'גיטין_4': {'קידומות': true},
        },
      );
      expect(hl.matcher, isNotNull);
      expect(hl.combinedPattern, '(?!)');
      final text = List.filled(100, 'ואמר ').join();
      final watch = Stopwatch()..start();
      expect(_compile(hl.combinedPattern).hasMatch(text), isFalse);
      expect(_PreparedPattern(hl).hasMatch(text), isFalse);
      expect(watch.elapsed, lessThan(const Duration(seconds: 2)));
      expect(_PreparedPattern(hl).hasMatch('גיטין $text'), isFalse);
      expect(
        _PreparedPattern(
          hl,
        ).hasMatch('$text${List.filled(31, 'דבר ').join()}גיטין'),
        isFalse,
      );
    });

    test('each spelling variant has its own bounded affixes', () {
      final hl = _pattern(
        'אמר תורה',
        options: {
          'תורה_1': {'חלק ממילה': true, 'כתיב מלא/חסר': true},
        },
      );
      final matches = _PreparedPattern(hl).matches('אמר אאבתרה');
      expect(matches, hasLength(1));
      expect(matches.single.wordRanges.last.start, 7);
      expect(matches.single.wordRanges.last.end, 10);
    });

    test('שאילתה ריקה או ניקוד-בלבד מחזירה null', () {
      for (final query in ['', '   ', 'ְָ']) {
        expect(
          generateHighlightPattern(
            query: query,
            distance: 0,
            customSpacing: const {},
            alternativeWords: const {},
            searchOptions: const {},
          ),
          isNull,
          reason: 'query: "$query"',
        );
      }
    });
  }, skip: skipReason ?? false);

  RegExp compileLiteral(String query) {
    final pattern = generateLiteralHighlightPattern(query: query);
    return RegExp(pattern!, caseSensitive: false, unicode: true);
  }

  group('generateLiteralHighlightPattern', () {
    test('מדגיש מילה צמודה לגרשיים של ציטוט (״הרעתי״)', () {
      final regex = compileLiteral('הרעתי');
      const text = 'דכתיב: ״ואשר הרעתי״.';
      final match = regex.firstMatch(text);
      expect(match, isNotNull);
      expect(match!.group(0), 'הרעתי');
    });

    test('מדגיש מילה מנוקדת צמודה לגרשיים', () {
      final regex = compileLiteral('הרעתי');
      expect(regex.hasMatch('דִּכְתִיב: ״וַאֲשֶׁר הֲרֵעֹתִי״.'), isTrue);
    });

    test('גרש (׳) הוא גבול מילה', () {
      expect(compileLiteral('ר').hasMatch('ר׳ עקיבא'), isTrue);
    });

    test('ליגטורת יידיש נשארת אות — מונעת התאמה חלקית', () {
      expect(compileLiteral('שמע').hasMatch('שמעװ'), isFalse);
    });

    test('גרשיים נגרר בשאילתה מאומת אך לא נכלל בהדגשה', () {
      final match = compileLiteral('הרעתי"').firstMatch('דכתיב: ״ואשר הרעתי״.');
      expect(match, isNotNull);
      expect(match!.group(0), 'הרעתי');
    });

    test('גרש סוגר לקסיקלי (תוס׳) נשאר בהדגשה', () {
      final match = compileLiteral('תוס׳').firstMatch('כתבו תוס׳ שם');
      expect(match, isNotNull);
      expect(match!.group(0), 'תוס׳');
    });

    test('גרשיים פנימי אינו גבול — "רש" לא מתאים בתוך רש״י', () {
      expect(compileLiteral('רש').hasMatch('אמר רש״י כאן'), isFalse);
    });

    test('גרש פנימי אינו גבול — "ד" לא מתאים בתוך ד׳אש', () {
      expect(compileLiteral('ד').hasMatch('ד׳אש'), isFalse);
    });

    test('אחרי גרשיים פנימי אינו גבול — "י" לא מתאים בתוך רש״י', () {
      expect(compileLiteral('י').hasMatch('רש״י'), isFalse);
    });

    test('ניקוד אינו עוקף את גבול המילה הימני', () {
      // backtracking של [ניקוד]* השאיר סימן בין ההתאמה לאות הבאה —
      // ה-lookahead חייב לדלג על סימנים צמודים בעצמו.
      expect(compileLiteral('אמר').hasMatch('אָמַרְתִּי'), isFalse);
      expect(compileLiteral('אב').hasMatch('אָבֿג'), isFalse);
      expect(compileLiteral('אב').hasMatch('אָבֿ״ג'), isFalse);
    });

    test('זוג גרשים (\'\') נחשב גרשיים — אינו גבול בין אותיות', () {
      expect(compileLiteral('אב').hasMatch("אב''ג"), isFalse);
      expect(compileLiteral('ג').hasMatch("אב''ג"), isFalse);
      expect(compileLiteral('אב').hasMatch('אב׳׳ג'), isFalse);
    });

    test('סימן צמוד אחרי גרש/גרשיים אינו עוקף את הגבול', () {
      // הטוקנייזר רואה גרש→סימן→אות כחלק מאותו טוקן — גם הגבול חייב.
      expect(compileLiteral('אב').hasMatch('אב״ֿג'), isFalse);
      expect(compileLiteral('ג').hasMatch('אב״ֿג'), isFalse);
      expect(compileLiteral('אב').hasMatch('אב׳ֿג'), isFalse);
      expect(compileLiteral('אב').hasMatch('אב׳ֿ׳ג'), isFalse);
      expect(compileLiteral('אב').hasMatch('אב״ֿ״ג'), isFalse);
    });

    test('רצפי ציטוט לא-תקינים נשארים גבול', () {
      expect(compileLiteral('אב').hasMatch('אב""ג'), isTrue);
      expect(compileLiteral('אב').hasMatch("אב'''ג"), isTrue);
      expect(compileLiteral('אב').hasMatch('אב\'"ג'), isTrue);
    });

    test('רצפי-ציטוט חוקיים המשורשרים בסימנים צמודים — טוקן אחד', () {
      // Q (סימן+ Q)* — כמו הטוקנייזר (רמב''ְ"ם הוא טוקן אחד).
      const chained = [
        'אב\'\'ְ"ג',
        'אב״ָ׳׳ג',
        'אב\'ֿ״ג',
        'אב״ֿ׳ג',
        'אב״ֿ״ֿ״ג',
        'אב\'ֿ\'ֿ\'ג',
      ];
      for (final text in chained) {
        expect(
          compileLiteral('אב').hasMatch(text),
          isFalse,
          reason: 'אב בתוך $text',
        );
        expect(
          compileLiteral('ג').hasMatch(text),
          isFalse,
          reason: 'ג בתוך $text',
        );
      }
    });

    test('מילה מנוקדת שלמה עדיין נמצאת', () {
      final match = compileLiteral('אמר').firstMatch('הוּא אָמַר לִי');
      expect(match, isNotNull);
      expect(match!.group(0), 'אָמַר');
    });

    test('גרשיים פנימי (ראשי-תיבות) נשאר בהדגשה', () {
      final match = compileLiteral('רש"י').firstMatch('אמר רש״י כאן');
      expect(match, isNotNull);
      expect(match!.group(0), 'רש״י');
    });

    test('שאילתה ללא גרשיים תופסת ראשי תיבות מודפסים', () {
      // Otzaria/otzaria#1054: החיפוש המקומי חייב להסכים עם ההדגשה
      // והאינדקס, שמטמיעים גם טוקן-תאום נטול-גרשיים.
      final regex = compileLiteral('רשי');
      expect(regex.hasMatch('אמר רש״י כאן'), isTrue);
      expect(regex.hasMatch("אמר רש''י כאן"), isTrue);
      expect(regex.hasMatch('אמר רשי כאן'), isTrue);
      expect(regex.hasMatch('אמר רש י כאן'), isFalse);
    });

    test('ביטוי רב-מילים עם גרש פנימי (ר׳ עקיבא) נמצא', () {
      final match = compileLiteral('ר׳ עקיבא').firstMatch('אמר ר׳ עקיבא שלום');
      expect(match, isNotNull);
      expect(match!.group(0), 'ר׳ עקיבא');
    });

    test('מפריד המילים סובל מקף עברי בטקסט גולמי', () {
      expect(compileLiteral('אשר שמע').hasMatch('אשר־שמע משה'), isTrue);
    });

    test('פיסוק דבוק בין המילים — כמו טוקנים סמוכים באינדקס', () {
      // `strip_html_for_indexing` והטוקנייזר משמיטים את הפיסוק, ולכן
      // `תדע, זרעך` הוא ביטוי סמוך באינדקס. מפריד צר (רווח/מקף בלבד)
      // החטיא אותו: החיפוש הגלובלי מצא, וההדגשה בספר לא.
      final pattern = compileLiteral('תדע זרעך');
      for (final text in [
        'תדע זרעך',
        'תדע   זרעך',
        'תדע, זרעך',
        'תדע. זרעך',
        'תדע: זרעך',
        'תדע; זרעך',
        'תדע (זרעך)',
        'תדע<b> </b>זרעך',
        'תדע ׀ זרעך',
      ]) {
        expect(pattern.hasMatch(text), isTrue, reason: text);
      }
    });

    test('מילים דבוקות ללא מפריד אינן מתאימות', () {
      expect(compileLiteral('תדע זרעך').hasMatch('תדעזרעך'), isFalse);
    });

    test('שאילתה ריקה או רווחים בלבד מחזירה null', () {
      for (final query in ['', '   ']) {
        expect(
          generateLiteralHighlightPattern(query: query),
          isNull,
          reason: 'query: "$query"',
        );
      }
    });
  }, skip: skipReason ?? false);
}
