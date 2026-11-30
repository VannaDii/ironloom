import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:ironloom_operator/pages/local_binding_editor.dart';

LocalModelBinding initial() => LocalModelBinding.fromJson({
  'inventory_id': 'inventory-A',
  'weights': ['weights with spaces.gguf', 'folder/new\nline.gguf'],
  'tokenizer': 'tokenizer.json',
  'template': 'chat.jinja',
  'options': {
    'context_tokens': '8192',
    'concurrency': '2',
    'accelerators': ['accelerator'],
    'draft': {
      'model_id': 'draft',
      'revision': 'pinned',
      'checkpoint_hash': 'hash',
      'quantization': 'q4',
      'weight_bytes': '42',
    },
    'cache': {
      'cache_id': 'cache',
      'conversation_id': 'conversation',
      'owner': 'owner',
      'capacity_bytes': '100',
    },
  },
});
Map<String, Object?> page(String inventory, String file, {String? after}) => {
  'inventory_id': inventory,
  'repository_id': 'huggingface:publisher/model',
  'source': {
    'host': 'huggingface',
    'publisher': 'publisher',
    'revision': 'pinned',
    'repository_url': 'https://huggingface.co/publisher/model',
    'access': 'accessible',
  },
  'files': [
    {'path': file, 'checksum_provenance': 'unknown'},
  ],
  'next_after': after,
};
Widget editor(
  GlobalKey<LocalBindingEditorState> key,
  IronloomClient client, {
  ProjectId? project,
  LocalModelBinding? binding,
}) => MaterialApp(
  home: Scaffold(
    body: SingleChildScrollView(
      child: LocalBindingEditor(
        key: key,
        client: client,
        project: project,
        initial: binding,
      ),
    ),
  ),
);
void main() {
  testWidgets('exact filenames and every engine option survive editing', (
    tester,
  ) async {
    final key = GlobalKey<LocalBindingEditorState>();
    final client = IronloomClient(
      ServerConnection(Uri.parse('https://fixture/')),
      MockClient((_) async => http.Response('', 500)),
    );
    final binding = initial();
    await tester.pumpWidget(editor(key, client, binding: binding));
    expect(key.currentState!.binding()!.toJson(), binding.toJson());
    expect(find.text('folder/new\nline.gguf'), findsOneWidget);
    expect(key.currentState!.binding()!.options.memoryAllowanceBytes, isNull);
    key
            .currentState!
            .fields['Total memory allowance in bytes (optional)']!
            .text =
        '80';
    expect(
      key.currentState!.binding()!.options.memoryAllowanceBytes?.toJson(),
      '80',
    );
    key
            .currentState!
            .fields['Total memory allowance in bytes (optional)']!
            .text =
        '0';
    expect(() => key.currentState!.binding(), throwsA(isA<ValidationErrors>()));
    key.currentState!.fields['Total memory allowance in bytes (optional)']!
        .clear();
    expect(key.currentState!.binding()!.options.memoryAllowanceBytes, isNull);

    await tester.enterText(
      find.widgetWithText(TextField, 'Inventory ID'),
      'inventory-B',
    );
    expect(() => key.currentState!.binding(), throwsA(isA<ValidationErrors>()));
  });
  testWidgets('scoped pagination ignores replies for a prior inventory', (
    tester,
  ) async {
    final key = GlobalKey<LocalBindingEditorState>();
    late Completer<http.Response> pending;
    final requests = <Uri>[];
    final client = IronloomClient(
      ServerConnection(Uri.parse('https://fixture/')),
      MockClient((request) async {
        requests.add(request.url);
        if (requests.length == 1) return pending.future;
        final more = request.url.queryParameters['after'];
        return http.Response(
          jsonEncode(
            page(
              'inventory-B',
              more == null ? 'one file.gguf' : 'two\nfile.gguf',
              after: more == null ? 'next' : null,
            ),
          ),
          200,
        );
      }),
    );
    await tester.pumpWidget(
      editor(key, client, project: ProjectId('private'), binding: initial()),
    );
    await tester.runAsync(() async {
      pending = Completer<http.Response>();
      final stale = key.currentState!.load();
      await Future<void>.delayed(Duration.zero);
      key.currentState!.fields['Inventory ID']!.text = 'inventory-B';
      await key.currentState!.load();
      await key.currentState!.load(more: true);
      pending.complete(
        http.Response(jsonEncode(page('inventory-A', 'stale.gguf')), 200),
      );
      await stale;
    });
    await tester.pump();
    expect(
      requests.every((url) => url.queryParameters['project_id'] == 'private'),
      isTrue,
    );
    expect(requests.last.queryParameters['after'], 'next');
    expect(find.text('stale.gguf'), findsNothing);
    final names = tester
        .widgetList<CheckboxListTile>(find.byType(CheckboxListTile))
        .map((tile) => (tile.title! as Text).data)
        .toList();
    expect(names, ['one file.gguf', 'two\nfile.gguf']);
    expect(
      tester
          .widgetList<CheckboxListTile>(find.byType(CheckboxListTile))
          .every((tile) => !tile.value!),
      isTrue,
    );
  });
  testWidgets('revoked access clears choices and blocks saving', (
    tester,
  ) async {
    final key = GlobalKey<LocalBindingEditorState>();
    final client = IronloomClient(
      ServerConnection(Uri.parse('https://fixture/')),
      MockClient((_) async => http.Response('', 403)),
    );
    await tester.pumpWidget(editor(key, client, binding: initial()));
    await tester.runAsync(
      () => expectLater(key.currentState!.load(), throwsA(isA<ApiFailure>())),
    );
    await tester.pump();
    expect(() => key.currentState!.binding(), throwsStateError);
    expect(find.text('weights with spaces.gguf'), findsNothing);
    expect(find.textContaining('Refresh access before saving'), findsOneWidget);
  });
}
