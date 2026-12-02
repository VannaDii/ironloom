import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:ironloom_operator/pages/models_page.dart';
import 'package:ironloom_operator/widgets.dart';

import 'authentication_test.dart' show settleHttp;

void main() {
  testWidgets(
    'fresh download binds the selected host rather than repository text',
    (tester) async {
      Map<String, dynamic>? sent;
      final source = {
        'publisher': 'publisher',
        'host': 'modelscope',
        'repository_url': 'https://modelscope.cn/models/publisher/model',
        'revision': 'pinned',
        'access': 'accessible',
      };
      final model = {
        'repository_id': 'huggingface:publisher/model',
        'model_id': 'model',
        'source': source,
      };
      final client = IronloomClient(
        ServerConnection(Uri.parse('https://downloads.fixture/')),
        MockClient((request) async {
          if (request.url.path.endsWith('/search')) {
            return http.Response(
              jsonEncode({
                'models': [model],
                'next_after': null,
              }),
              200,
            );
          }
          if (request.url.path.endsWith('/inventory')) {
            return http.Response(
              jsonEncode({'models': [], 'next_after': null}),
              200,
            );
          }
          if (request.url.path.endsWith('/events')) {
            return http.Response(
              'event: ironloom.download\nid: 0\ndata: ${jsonEncode({
                'watermark': '0',
                'progress': {'repository_id': model['repository_id'], 'download_id': 'fresh', 'source': source, 'received_bytes': '0', 'cancel_requested': false, 'terminated': true},
              })}\n\n',
              200,
            );
          }
          sent = jsonDecode(request.body) as Map<String, dynamic>;
          return http.Response(
            jsonEncode({
              'repository_id': model['repository_id'],
              'download_id': 'fresh',
              'source': source,
              'received_bytes': '0',
              'cancel_requested': false,
              'terminated': true,
            }),
            200,
          );
        }),
      );
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(body: ModelsPage(client: client)),
        ),
      );
      await tester.enterText(
        find.widgetWithText(TextField, 'Search models'),
        'model',
      );
      await tester.tap(find.text('Search source catalogs'));
      for (var i = 0; i < 3; i++) {
        await tester.runAsync(
          () => Future<void>.delayed(const Duration(milliseconds: 20)),
        );
        await tester.pump();
      }
      await tester.scrollUntilVisible(
        find.text('Download this revision'),
        300,
        scrollable: find
            .descendant(
              of: find.byType(PageBody),
              matching: find.byType(Scrollable),
            )
            .first,
      );
      await tester.pumpAndSettle();
      await tester.tap(find.text('Download this revision'));
      for (var i = 0; i < 3; i++) {
        await tester.runAsync(
          () => Future<void>.delayed(const Duration(milliseconds: 20)),
        );
        await tester.pump();
      }
      expect(sent?['host'], 'modelscope');
      expect(sent?['repository_id'], 'huggingface:publisher/model');
      expect(sent?['revision'], 'pinned');
      await tester.pumpWidget(const SizedBox());
      client.close();
    },
  );

  testWidgets(
    'saved transfer restores repository binding and retains its pinned revision',
    (tester) async {
      Map<String, Object?>? sent;
      final client = IronloomClient(
        ServerConnection(Uri.parse('https://downloads.fixture/')),
        MockClient((request) async {
          if (request.method == 'POST') {
            sent = jsonDecode(request.body) as Map<String, Object?>;
          }
          final progress = {
            'repository_id': 'huggingface:publisher/model',
            'download_id': 'job',
            'source': {
              'publisher': 'publisher',
              'host': 'huggingface',
              'repository_url': 'https://huggingface.co/publisher/model',
              'revision': 'old-revision',
              'access': 'accessible',
            },
            'received_bytes': '0',
            'total_bytes': '4',
            'cancel_requested': sent != null,
            'terminated': sent != null,
          };
          return http.Response(
            request.url.path.endsWith('/events')
                ? 'event: ironloom.download\nid: 0\ndata: ${jsonEncode({'watermark': '0', 'progress': progress})}\n\n'
                : jsonEncode(progress),
            200,
          );
        }),
      );
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(body: ModelsPage(client: client)),
        ),
      );
      final scrollable = find
          .descendant(
            of: find.byType(PageBody),
            matching: find.byType(Scrollable),
          )
          .first;
      await tester.scrollUntilVisible(
        find.widgetWithText(TextField, 'Persisted download ID'),
        300,
        scrollable: scrollable,
      );
      await tester.enterText(
        find.widgetWithText(TextField, 'Persisted download ID'),
        'job',
      );
      await tester.tap(
        find.widgetWithText(FilledButton, 'Read saved progress'),
      );
      for (var i = 0; i < 3; i++) {
        await tester.runAsync(
          () => Future<void>.delayed(const Duration(milliseconds: 20)),
        );
        await tester.pump(const Duration(milliseconds: 100));
      }
      await tester.scrollUntilVisible(
        find.widgetWithText(FilledButton, 'Cancel download'),
        200,
        scrollable: scrollable,
      );
      await tester.ensureVisible(
        find.widgetWithText(FilledButton, 'Cancel download'),
      );
      await tester.pump();
      await tester.tap(find.widgetWithText(FilledButton, 'Cancel download'));
      for (var i = 0; i < 3; i++) {
        await tester.runAsync(
          () => Future<void>.delayed(const Duration(milliseconds: 20)),
        );
        await tester.pump(const Duration(milliseconds: 100));
      }
      expect(sent?['host'], 'huggingface');
      expect(sent?['repository_id'], 'huggingface:publisher/model');
      expect(sent?['revision'], 'old-revision');
      expect(sent?['operation'], 'cancel');
      await tester.pumpWidget(const SizedBox());
      client.close();
    },
  );
  testWidgets(
    'download payloads push on one stream and disposal cancels private viewer',
    (tester) async {
      var reads = 0;
      var canceled = false;
      final stream = StreamController<List<int>>(
        onCancel: () {
          canceled = true;
        },
      );
      final client = IronloomClient(
        ServerConnection(Uri.parse('https://downloads.fixture/')),
        MockClient.streaming((request, body) async {
          await body.drain<void>();
          expect(request.url.path, '/api/v1/models/downloads/job/events');
          reads++;
          return http.StreamedResponse(stream.stream, 200);
        }),
      );
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(body: ModelsPage(client: client)),
        ),
      );
      final scrollable = find
          .descendant(
            of: find.byType(PageBody),
            matching: find.byType(Scrollable),
          )
          .first;
      await tester.scrollUntilVisible(
        find.widgetWithText(TextField, 'Persisted download ID'),
        300,
        scrollable: scrollable,
      );
      await tester.enterText(
        find.widgetWithText(TextField, 'Persisted download ID'),
        'job',
      );
      await tester.tap(
        find.widgetWithText(FilledButton, 'Read saved progress'),
      );
      await settleHttp(tester);
      void push(String bytes, String cursor) => stream.add(
        utf8.encode(
          'event: ironloom.download\nid: $cursor\ndata: ${jsonEncode({
            'watermark': cursor,
            'progress': {
              'repository_id': 'huggingface:publisher/model',
              'download_id': 'job',
              'source': {'publisher': 'publisher', 'host': 'huggingface', 'repository_url': 'https://huggingface.co/publisher/model', 'revision': 'original', 'access': 'accessible'},
              'received_bytes': bytes,
              'total_bytes': '10',
              'cancel_requested': false,
              'terminated': false,
            },
          })}\n\n',
        ),
      );
      push('1', '0');
      await settleHttp(tester);
      expect(find.textContaining('1 / 10'), findsOneWidget);
      await tester.pump(const Duration(seconds: 20));
      expect(reads, 1);
      push('7', '1');
      await settleHttp(tester);
      expect(find.textContaining('7 / 10'), findsOneWidget);
      await tester.pumpWidget(const SizedBox());
      await settleHttp(tester);
      expect(canceled, isTrue);
      expect(reads, 1);
      await tester.runAsync(() => stream.close());
      client.close();
    },
  );
  testWidgets(
    'late control completion cannot recreate a viewer after client selection changes',
    (tester) async {
      final pending = Completer<http.Response>();
      var oldViews = 0;
      var commands = 0;
      var newViews = 0;
      final progress = {
        'repository_id': 'huggingface:publisher/model',
        'download_id': 'job',
        'source': {
          'publisher': 'publisher',
          'host': 'huggingface',
          'repository_url': 'https://huggingface.co/publisher/model',
          'revision': 'original',
          'access': 'accessible',
        },
        'received_bytes': '1',
        'cancel_requested': false,
        'terminated': false,
      };
      final old = IronloomClient(
        ServerConnection(Uri.parse('https://old.fixture/')),
        MockClient((request) async {
          if (request.method == 'POST') {
            commands++;
            return pending.future;
          }
          oldViews++;
          return http.Response(
            'event: ironloom.download\nid: 1\ndata: ${jsonEncode({'watermark': '1', 'progress': progress})}\n\n',
            200,
          );
        }),
      );
      final replacement = IronloomClient(
        ServerConnection(Uri.parse('https://new.fixture/')),
        MockClient((request) async {
          newViews++;
          return http.Response('{}', 500);
        }),
      );
      Widget page(IronloomClient api) => MaterialApp(
        home: Scaffold(body: ModelsPage(client: api)),
      );
      await tester.pumpWidget(page(old));
      final scrollable = find
          .descendant(
            of: find.byType(PageBody),
            matching: find.byType(Scrollable),
          )
          .first;
      await tester.scrollUntilVisible(
        find.widgetWithText(TextField, 'Persisted download ID'),
        300,
        scrollable: scrollable,
      );
      await tester.enterText(
        find.widgetWithText(TextField, 'Persisted download ID'),
        'job',
      );
      await tester.tap(
        find.widgetWithText(FilledButton, 'Read saved progress'),
      );
      await settleHttp(tester);
      await tester.scrollUntilVisible(
        find.widgetWithText(FilledButton, 'Cancel download'),
        200,
        scrollable: scrollable,
      );
      await tester.ensureVisible(
        find.widgetWithText(FilledButton, 'Cancel download'),
      );
      await tester.pump();
      await tester.tap(find.widgetWithText(FilledButton, 'Cancel download'));
      await settleHttp(tester);
      expect(
        commands,
        1,
        reason: 'actual control is awaiting its real response',
      );
      expect(pending.isCompleted, isFalse);
      await tester.pumpWidget(page(replacement));
      pending.complete(
        http.Response(jsonEncode({...progress, 'cancel_requested': true}), 200),
      );
      await settleHttp(tester);
      expect(oldViews, 1);
      expect(
        newViews,
        0,
        reason:
            'an old command cannot open its download on the replacement client',
      );
      expect(find.textContaining('Pinned revision: original'), findsNothing);
      await tester.pumpWidget(const SizedBox());
      old.close();
      replacement.close();
    },
  );
  testWidgets(
    'late start completion cannot restore a view after configuration selection changes',
    (tester) async {
      final pending = Completer<http.Response>();
      var commands = 0;
      var streams = 0;
      final source = {
        'publisher': 'publisher',
        'host': 'modelscope',
        'repository_url': 'https://modelscope.cn/models/publisher/model',
        'revision': 'pinned',
        'access': 'accessible',
      };
      final client = IronloomClient(
        ServerConnection(Uri.parse('https://downloads.fixture/')),
        MockClient((request) async {
          if (request.url.path.endsWith('/search')) {
            return http.Response(
              jsonEncode({
                'models': [
                  {
                    'repository_id': 'modelscope:publisher/model',
                    'model_id': 'model',
                    'source': source,
                  },
                ],
                'next_after': null,
              }),
              200,
            );
          }
          if (request.url.path.endsWith('/events')) {
            streams++;
            return http.Response('{}', 500);
          }
          commands++;
          return pending.future;
        }),
      );
      Widget page(String revision) => MaterialApp(
        home: Scaffold(
          body: ModelsPage(
            client: client,
            configurationRevision: Counter(revision),
          ),
        ),
      );
      await tester.pumpWidget(page('1'));
      await tester.enterText(
        find.widgetWithText(TextField, 'Search models'),
        'model',
      );
      await tester.tap(find.text('Search source catalogs'));
      await settleHttp(tester);
      final scrollable = find
          .descendant(
            of: find.byType(PageBody),
            matching: find.byType(Scrollable),
          )
          .first;
      await tester.scrollUntilVisible(
        find.text('Download this revision'),
        300,
        scrollable: scrollable,
      );
      await tester.ensureVisible(find.text('Download this revision'));
      await tester.pump();
      await tester.tap(find.text('Download this revision'));
      await settleHttp(tester);
      expect(commands, 1);
      await tester.pumpWidget(page('2'));
      pending.complete(
        http.Response(
          jsonEncode({
            'repository_id': 'modelscope:publisher/model',
            'download_id': 'late',
            'source': source,
            'received_bytes': '0',
            'cancel_requested': false,
            'terminated': false,
          }),
          200,
        ),
      );
      await settleHttp(tester);
      expect(
        streams,
        0,
        reason: 'original command completion cannot reopen the previous configuration selection',
      );
      expect(find.textContaining('Pinned revision: pinned'), findsNothing);
      await tester.pumpWidget(const SizedBox());
      client.close();
    },
  );
}
