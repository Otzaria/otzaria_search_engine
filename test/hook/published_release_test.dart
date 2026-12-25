import 'dart:io';
import 'dart:typed_data';

import 'package:ed25519_edwards/ed25519_edwards.dart' as ed;
import 'package:flutter_test/flutter_test.dart';

// Match the publisher's relative URIs: it is a standalone Dart package.
// ignore: avoid_relative_lib_imports
import '../../lib/src/hook/precompiled.dart';
// ignore: avoid_relative_lib_imports
import '../../lib/src/hook/rust_target.dart';
import '../../tool/precompiled_binaries/published_release.dart';

void main() {
  late Directory cache;
  late HttpServer server;
  late PrecompiledBinaries binaries;
  late ed.PrivateKey signingKey;
  late Map<String, List<int>> assets;
  late List<String> symbolMethods;
  final windows = [
    RustTarget.fromTriple('x86_64-pc-windows-msvc'),
    RustTarget.fromTriple('aarch64-pc-windows-msvc'),
  ];
  final linux = RustTarget.fromTriple('x86_64-unknown-linux-gnu');

  void publishLibrary(RustTarget target, Uint8List data) {
    final fileName = target.libraryFileName('search_engine');
    final path = '/precompiled_hash/${target.triple}_$fileName';
    assets[path] = data;
    assets['$path.sig'] = ed.sign(signingKey, data);
  }

  setUp(() async {
    cache = Directory.systemTemp.createTempSync('published_release_test');
    final keys = ed.generateKey();
    signingKey = keys.privateKey;
    assets = {};
    symbolMethods = [];
    server = await HttpServer.bind(InternetAddress.loopbackIPv4, 0);
    server.listen((request) async {
      if (request.uri.path.endsWith('.pdb')) {
        symbolMethods.add(request.method);
      }
      final bytes = assets[request.uri.path];
      if (bytes == null) {
        request.response.statusCode = HttpStatus.notFound;
      } else {
        request.response.contentLength = bytes.length;
        if (request.method != 'HEAD') request.response.add(bytes);
      }
      await request.response.close();
    });
    binaries = PrecompiledBinaries(
      urlPrefix: 'http://127.0.0.1:${server.port}/precompiled_',
      publicKeyHex: keys.publicKey.bytes
          .map((byte) => byte.toRadixString(16).padLeft(2, '0'))
          .join(),
    );
    // A partial upload may have every library and signature but no symbols.
    for (final target in [...windows, linux]) {
      publishLibrary(target, Uint8List.fromList([1, 2, 3]));
    }
  });

  tearDown(() async {
    await server.close(force: true);
    cache.deleteSync(recursive: true);
  });

  Future<List<String>> verify(Iterable<RustTarget> targets) =>
      verifyPublishedRelease(
        binaries: binaries,
        crateHash: 'hash',
        libraryName: 'search_engine',
        cacheDir: cache.path,
        targets: targets,
      );

  String libraryPath(RustTarget target) =>
      '/precompiled_hash/${target.triple}_search_engine.dll';

  String symbolsPath(RustTarget target) {
    final asset = windowsPdbAssetName(
      target: target,
      libraryFileName: 'search_engine.dll',
      libraryBytes: assets[libraryPath(target)]!,
    );
    return '/precompiled_hash/$asset';
  }

  void publishSymbols(RustTarget target, {bool empty = false}) {
    assets[symbolsPath(target)] = empty ? [] : [4, 5, 6];
  }

  test('PDB names include the DLL SHA-256 in lowercase', () {
    for (final target in windows) {
      expect(
        windowsPdbAssetName(
          target: target,
          libraryFileName: 'search_engine.dll',
          libraryBytes: [1, 2, 3],
        ),
        '${target.triple}_search_engine.'
        '039058c6f2c0cb492c533b0a4d14ef77cc0f78abccced5287d84a1a2011cfb81.pdb',
      );
    }
  });

  test(
    'an interrupted upload stays incomplete until both PDBs exist',
    () async {
      expect(await verify(windows), hasLength(2));
      publishSymbols(windows.first);
      final failures = await verify(windows);
      expect(failures, hasLength(1));
      expect(failures.single, contains(windows.last.triple));
      publishSymbols(windows.last);
      expect(await verify(windows), isEmpty);
      // Completeness checks must not download the potentially large PDBs.
      expect(symbolMethods, everyElement('HEAD'));
      expect(symbolMethods, hasLength(6));
    },
  );

  test('an empty PDB does not make an interrupted release complete', () async {
    publishSymbols(windows.first, empty: true);
    expect(await verify([windows.first]), hasLength(1));
  });

  test(
    'a PDB from before a DLL replacement cannot complete a release',
    () async {
      final replaced = windows.first;
      publishSymbols(replaced);
      final oldSymbols = symbolsPath(replaced);
      // One architecture is complete, but the other one makes prepare rebuild.
      expect(await verify(windows), hasLength(1));

      // A retry replaces this DLL and its signature, then stops before its PDB.
      // Meanwhile the other architecture finishes. The old PDB remains nonempty.
      publishLibrary(replaced, Uint8List.fromList([1, 2, 4]));
      publishSymbols(windows.last);
      cache.deleteSync(recursive: true);
      cache.createSync(); // The next workflow verifies with a fresh cache.
      final failures = await verify(windows);
      expect(failures, hasLength(1));
      expect(failures.single, contains(replaced.triple));
      expect(
        failures.single,
        contains(
          'd4b29a968c40173638ded8d174c86957afa211be479cee020dba5dfe127d91ca',
        ),
      );
      expect(assets[oldSymbols], isNotEmpty);

      publishSymbols(replaced);
      expect(await verify(windows), isEmpty);
      expect(symbolMethods, everyElement('HEAD'));
    },
  );

  test('a legacy PDB name cannot complete a release', () async {
    final target = windows.first;
    assets['/precompiled_hash/${target.triple}_search_engine.pdb'] = [4, 5, 6];
    expect(await verify([target]), hasLength(1));
  });

  test('other targets need only their signed library', () async {
    expect(await verify([linux]), isEmpty);
    expect(symbolMethods, isEmpty);
  });

  test('symbols do not excuse a bad library signature', () async {
    publishSymbols(windows.first);
    assets['/precompiled_hash/${windows.first.triple}_search_engine.dll'] = [9];
    final failures = await verify([windows.first]);
    expect(failures, hasLength(1));
    expect(failures.single, contains('INVALID'));
    expect(symbolMethods, isEmpty);
  });
}
