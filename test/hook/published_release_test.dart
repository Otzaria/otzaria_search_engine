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
  late Map<String, List<int>> assets;
  late List<String> symbolMethods;
  final windows = [
    RustTarget.fromTriple('x86_64-pc-windows-msvc'),
    RustTarget.fromTriple('aarch64-pc-windows-msvc'),
  ];
  final linux = RustTarget.fromTriple('x86_64-unknown-linux-gnu');

  setUp(() async {
    cache = Directory.systemTemp.createTempSync('published_release_test');
    final keys = ed.generateKey();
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
      final name = target.libraryFileName('search_engine');
      final path = '/precompiled_hash/${target.triple}_$name';
      final data = Uint8List.fromList([1, 2, 3]);
      assets[path] = data;
      assets['$path.sig'] = ed.sign(keys.privateKey, data);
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

  void publishSymbols(RustTarget target, {bool empty = false}) {
    assets['/precompiled_hash/${target.triple}_search_engine.pdb'] = empty
        ? []
        : [4, 5, 6];
  }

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
  });
}
