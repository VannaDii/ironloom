import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:ironloom_operator/pages/assignment_instructions.dart';

import 'authentication_test.dart' show settleHttp;

List<int> copies(
  String assignment,
  String acknowledged,
  String watermark,
) => utf8.encode(
  'event: ironloom.instructions\nid: $watermark\ndata: ${jsonEncode({
    'assignment_id': assignment,
    'watermark': watermark,
    'copies': [
      {'assignment_id': assignment, 'instruction_id': 'instructions-$assignment', 'revision': '2', 'acknowledged_revision': acknowledged, 'content': 'Private role instructions $assignment'},
    ],
  })}\n\n',
);
Widget panel(IronloomClient client, String assignment) => MaterialApp(
  home: Scaffold(
    body: SingleChildScrollView(
      child: AssignmentInstructions(
        client: client,
        assignment: AssignmentId(assignment),
      ),
    ),
  ),
);
void main() {
  testWidgets(
    'actual pushed copies update without timers and clear on quiet revocation',
    (tester) async {
      var reads = 0;
      var canceled = false;
      final stream = StreamController<List<int>>(
        onCancel: () {
          canceled = true;
        },
      );
      final client = IronloomClient(
        ServerConnection(Uri.parse('https://service/')),
        MockClient.streaming((request, body) async {
          await body.drain<void>();
          expect(request.url.path, '/api/v1/assignments/A/instructions/events');
          reads++;
          return http.StreamedResponse(stream.stream, 200);
        }),
      );
      await tester.pumpWidget(panel(client, 'A'));
      await tester.tap(find.text('Read active instruction copies'));
      await settleHttp(tester);
      stream.add(copies('A', '1', '0'));
      await settleHttp(tester);
      expect(find.textContaining('worker update pending'), findsOneWidget);
      await tester.pump(const Duration(seconds: 20));
      expect(reads, 1);
      stream.add(copies('A', '2', '1'));
      await settleHttp(tester);
      expect(find.textContaining('acknowledged by worker'), findsOneWidget);
      stream.add(
        utf8.encode(
          'event: ironloom.error\ndata: {"authentication":"forbidden"}\n\n',
        ),
      );
      await settleHttp(tester);
      expect(find.text('instructions-A'), findsNothing);
      expect(find.textContaining('permission'), findsOneWidget);
      expect(canceled, isTrue);
      await tester.pumpWidget(const SizedBox());
      await tester.runAsync(() => stream.close());
      client.close();
      await tester.pump();
    },
  );

  testWidgets(
    'late old selection never replaces new copies and disposal cancels viewer only',
    (tester) async {
      final streams = <String, StreamController<List<int>>>{};
      final canceled = <String>{};
      final client = IronloomClient(
        ServerConnection(Uri.parse('https://service/')),
        MockClient.streaming((request, body) async {
          await body.drain<void>();
          final assignment = request.url.pathSegments[3];
          final stream = StreamController<List<int>>(
            onCancel: () {
              canceled.add(assignment);
            },
          );
          streams[assignment] = stream;
          return http.StreamedResponse(stream.stream, 200);
        }),
      );
      await tester.pumpWidget(panel(client, 'A'));
      await tester.tap(find.text('Read active instruction copies'));
      await settleHttp(tester);
      await tester.pumpWidget(panel(client, 'B'));
      await tester.tap(find.text('Read active instruction copies'));
      await settleHttp(tester);
      streams['B']!.add(copies('B', '2', '0'));
      streams['A']!.add(copies('A', '1', '9'));
      await settleHttp(tester);
      expect(find.text('instructions-B'), findsOneWidget);
      expect(find.text('instructions-A'), findsNothing);
      expect(canceled, contains('A'));
      await tester.pumpWidget(const SizedBox());
      await settleHttp(tester);
      expect(canceled, contains('B'));
      for (final stream in streams.values) {
        await tester.runAsync(() => stream.close());
      }
      client.close();
    },
  );

  testWidgets(
    'explicit reconnect carries last watermark; resync resets it without periodic GET',
    (tester) async {
      final streams = <StreamController<List<int>>>[];
      final headers = <String?>[];
      final client = IronloomClient(
        ServerConnection(Uri.parse('https://service/')),
        MockClient.streaming((request, body) async {
          await body.drain<void>();
          headers.add(request.headers['Last-Event-ID']);
          final stream = StreamController<List<int>>();
          streams.add(stream);
          return http.StreamedResponse(stream.stream, 200);
        }),
      );
      await tester.pumpWidget(panel(client, 'A'));
      await tester.tap(find.text('Read active instruction copies'));
      await settleHttp(tester);
      streams.last.add(copies('A', '2', '7'));
      await settleHttp(tester);
      await tester.runAsync(() => streams.last.close());
      await settleHttp(tester);
      await tester.tap(find.text('Reconnect instruction updates'));
      await settleHttp(tester);
      expect(headers, [null, '7']);
      streams.last.add(
        utf8.encode('event: ironloom.error\ndata: "resync_required"\n\n'),
      );
      await settleHttp(tester);
      await tester.tap(find.text('Read active instruction copies'));
      await settleHttp(tester);
      expect(headers, [null, '7', null]);
      await tester.pumpWidget(const SizedBox());
      await settleHttp(tester);
      for (final stream in streams) {
        await tester.runAsync(() => stream.close());
      }
      client.close();
    },
  );
}
