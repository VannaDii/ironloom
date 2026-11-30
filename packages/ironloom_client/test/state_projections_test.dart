import 'dart:async';
import 'dart:convert';

import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:test/test.dart';

String copies(
  String cursor, {
  String assignment = 'A',
  String? copyAssignment,
  String? id,
  String content = 'current content',
}) =>
    'event: ironloom.instructions\nid: ${id ?? cursor}\ndata: ${jsonEncode({
      'assignment_id': assignment,
      'watermark': cursor,
      'copies': copyAssignment == null ? <Object?>[] : <Object?>[
              {'assignment_id': copyAssignment, 'instruction_id': 'role', 'revision': '1', 'acknowledged_revision': '0', 'content': content},
            ],
    })}\n\n';
IronloomClient client(String body, {void Function(http.Request)? request}) =>
    IronloomClient(
      ServerConnection(Uri.parse('https://service/')),
      MockClient((value) async {
        request?.call(value);
        return http.Response(body, 200);
      }),
    );
void main() {
  test(
    'empty current list and zero watermark are valid route-scoped state',
    () async {
      final api = client(copies('0'));
      final value = await api.instructionCopyUpdates(AssignmentId('A')).single;
      expect(value.copies, isEmpty);
      expect(value.watermark.value, BigInt.zero);
      api.close();
    },
  );
  test('reconnect carries exact cursor; current coalesced payload owns its actual watermark', () async {
    final api = client(
      copies('8'),
      request: (request) {
        expect(request.url.path, '/api/v1/assignments/A/instructions/events');
        expect(request.headers['Last-Event-ID'], '3');
      },
    );
    final value = await api
        .instructionCopyUpdates(AssignmentId('A'), after: Counter('3'))
        .single;
    expect(value.watermark.value, BigInt.from(8));
    api.close();
  });
  test('foreign route/copy, mismatched frame ID and backwards snapshot fail closed', () async {
    for (final body in [
      copies('3', assignment: 'B'),
      copies('3', copyAssignment: 'B'),
      copies('3', id: '2'),
      copies('2'),
    ]) {
      final api = client(body);
      await expectLater(
        api
            .instructionCopyUpdates(AssignmentId('A'), after: Counter('3'))
            .toList(),
        throwsA(anyOf(isA<ApiFailure>(), isA<ValidationErrors>())),
      );
      api.close();
    }
  });
  test('duplicate/stale hints cannot replace latest state and quiet transport cancellation propagates', () async {
    var canceled = false;
    final bytes = StreamController<List<int>>(
      onCancel: () {
        canceled = true;
      },
    );
    final api = IronloomClient(
      ServerConnection(Uri.parse('https://service/')),
      MockClient.streaming((request, body) async {
        await body.drain<void>();
        return http.StreamedResponse(bytes.stream, 200);
      }),
    );
    final values = <InstructionCopiesProjection>[];
    final first = Completer<void>();
    final subscription = api.instructionCopyUpdates(AssignmentId('A')).listen((
      value,
    ) {
      values.add(value);
      if (!first.isCompleted) first.complete();
    });
    bytes.add(utf8.encode(copies('4') + copies('4') + copies('3')));
    await first.future;
    await subscription.cancel();
    expect(canceled, isTrue);
    expect(values.map((v) => v.watermark.toJson()), ['4']);
    await bytes.close();
    api.close();
  });
  test(
    'instruction snapshots retain the existing response allowance on reconnect',
    () async {
      final empty = jsonDecode(
        copies(
          '8',
          copyAssignment: 'A',
          content: '',
        ).split('data: ').last.trim(),
      ) as Map<String, Object?>;
      final listOverhead = utf8.encode(jsonEncode(empty['copies'])).length;
      for (final length in [
        1100 * 1024,
        IronloomClient.maxResponseBytes - listOverhead,
      ]) {
        final content = 'x' * length;
        final body = copies('8', copyAssignment: 'A', content: content);
        final projection = jsonDecode(
          body.split('data: ').last.trim(),
        ) as Map<String, Object?>;
        final api = IronloomClient(
          ServerConnection(Uri.parse('https://service/')),
          MockClient(
            (request) async => http.Response(
              request.url.path.endsWith('/events')
                  ? body
                  : jsonEncode(projection['copies']),
              200,
            ),
          ),
        );
        expect(
          (await api.instructionCopies(AssignmentId('A'))).single.content,
          content,
        );
        final value = await api
            .instructionCopyUpdates(AssignmentId('A'), after: Counter('7'))
            .single;
        expect(value.copies.single.content, content);
        api.close();
      }
    },
  );
  test('malformed and oversized frames remain bounded with explicit terminal errors', () async {
    for (final body in [
      'event: ironloom.instructions\nid: 0\ndata: {broken}\n\n',
      copies(
        '0',
        copyAssignment: 'A',
        content: 'x' * (IronloomClient.maxResponseBytes + 1),
      ),
    ]) {
      final api = client(body);
      await expectLater(
        api.instructionCopyUpdates(AssignmentId('A')).toList(),
        throwsA(anything),
      );
      api.close();
    }
  });
}
