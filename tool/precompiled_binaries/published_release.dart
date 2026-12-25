import 'dart:async';
import 'dart:io';

import 'package:code_assets/code_assets.dart';
import 'package:crypto/crypto.dart';
import 'package:path/path.dart' as p;

import '../../lib/src/hook/precompiled.dart';
import '../../lib/src/hook/rust_target.dart';

/// Checks the whole published artifact set before a release can skip building.
///
/// Libraries retain their signature verification. Each PDB's name includes the
/// verified DLL's SHA-256, so symbols left by an earlier build cannot complete
/// a partially replaced release. PDBs are developer-only assets, never loaded
/// by the hook: HEAD checks presence under that name, not the PDB's bytes or
/// authenticity, without downloading large symbols.
/// The Windows publisher CI separately validates the DLL/PDB identity and
/// source line information produced by the real release build.
Future<List<String>> verifyPublishedRelease({
  required PrecompiledBinaries binaries,
  required String crateHash,
  required String libraryName,
  required String cacheDir,
  Iterable<RustTarget> targets = RustTarget.all,
  void Function(String message)? log,
}) async {
  final failed = <String>[];
  for (final target in targets) {
    final fileName = target.libraryFileName(libraryName);
    File? library;
    String status;
    try {
      library = await binaries.fetch(
        crateHash: crateHash,
        target: target,
        fileName: fileName,
        cacheDir: cacheDir,
        strict: true,
      );
      status = library == null ? 'MISSING' : 'OK';
    } on StateError catch (error) {
      status = 'INVALID ($error)';
    }
    if (status != 'OK') failed.add('$target: $status');
    log?.call('${target.triple.padRight(28)} $status');

    if (target.os == OS.windows && library != null) {
      final asset = windowsPdbAssetName(
        target: target,
        libraryFileName: fileName,
        libraryBytes: library.readAsBytesSync(),
      );
      final present = await _hasNonemptyAsset(
        binaries.assetUri(crateHash, asset),
      );
      final symbolStatus = present ? 'OK' : 'MISSING or empty';
      if (!present) failed.add('$asset: $symbolStatus');
      log?.call('$asset $symbolStatus');
    }
  }
  return failed;
}

/// Names symbols for the exact DLL bytes that the publisher signed.
///
/// Rebuilding a target may change its DLL even when the crate hash is unchanged.
/// Including the DLL hash keeps an old PDB from satisfying a newer DLL's check
/// when an upload replaces the DLL and signature but stops before the PDB.
String windowsPdbAssetName({
  required RustTarget target,
  required String libraryFileName,
  required List<int> libraryBytes,
}) => PrecompiledBinaries.assetName(
  target,
  p.setExtension(libraryFileName, '.${sha256.convert(libraryBytes)}.pdb'),
);

Future<bool> _hasNonemptyAsset(Uri uri) async {
  final client = HttpClient()..connectionTimeout = const Duration(seconds: 30);
  try {
    final request = await client.headUrl(uri);
    final response = await request.close().timeout(const Duration(minutes: 1));
    final present =
        response.statusCode == HttpStatus.ok && response.contentLength > 0;
    await response.drain<void>().timeout(const Duration(minutes: 1));
    return present;
  } on IOException {
    return false;
  } on TimeoutException {
    return false;
  } finally {
    client.close(force: true);
  }
}
