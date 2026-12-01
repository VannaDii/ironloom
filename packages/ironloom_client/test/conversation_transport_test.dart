import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:test/test.dart';

Future<Socket> quietResponse(
  HttpRequest request,
  Completer<void> disconnected,
) async {
  final socket = await request.response.detachSocket(writeHeaders: false);
  socket.listen(
    (_) {},
    onDone: () {
      if (!disconnected.isCompleted) disconnected.complete();
    },
    onError: (Object error, StackTrace stack) {
      // An aborted HTTP request may reset TCP rather than send an orderly FIN.
      // In both cases require the socket's terminal onDone below.
      if (error is! SocketException && !disconnected.isCompleted) {
        disconnected.completeError(error, stack);
      }
    },
  );
  socket.write(
    'HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: connected\n\n',
  );
  await socket.flush();
  return socket;
}

void main() {
  test('cancel releases a real quiet HTTP conversation response', () async {
    final server = await HttpServer.bind(InternetAddress.loopbackIPv4, 0);
    final connected = Completer<void>();
    final disconnected = Completer<void>();
    final requests = <HttpRequest>[];
    Socket? socket;
    final listener = server.listen((request) async {
      requests.add(request);
      expect(request.uri.path, '/api/v1/events');
      expect(
        request.headers.value('last-event-id'),
        encodeCursor(
          ReplayCursor(
            conversationId: ConversationId('c'),
            sequence: Counter('7'),
          ),
        ),
      );
      socket = await quietResponse(request, disconnected);
      connected.complete();
    });
    final client = IronloomClient(
      ServerConnection(Uri.parse('http://127.0.0.1:${server.port}/')),
      http.Client(),
    );
    StreamSubscription<ServiceEvent>? subscription;
    var closing = false;
    final errors = <Object>[];
    try {
      subscription = client
          .events(
            ReplayCursor(
              conversationId: ConversationId('c'),
              sequence: Counter('7'),
            ),
          )
          .listen(
            (_) => fail('the response remains quiet'),
            onError: (Object error) {
              if (!closing) errors.add(error);
            },
          );
      await connected.future.timeout(const Duration(seconds: 2));
      await subscription.cancel().timeout(const Duration(seconds: 2));
      // The socket closes without the server publishing another frame or EOF.
      await disconnected.future.timeout(const Duration(seconds: 2));
      expect(requests, hasLength(1));
      expect(errors, isEmpty);
    } finally {
      closing = true;
      client.close();
      socket?.destroy();
      await server.close(force: true);
      await subscription?.cancel();
      await listener.cancel();
    }
  });
  test('cancel before headers aborts the original request and discards its late body', () async {
    final requested = Completer<void>();
    final aborted = Completer<void>();
    final canceled = Completer<void>();
    final response = Completer<http.StreamedResponse>();
    final bytes = StreamController<List<int>>(onCancel: canceled.complete);
    final client = IronloomClient(
      ServerConnection(Uri.parse('https://service/')),
      MockClient.streaming((request, body) async {
        await body.drain<void>();
        unawaited(
          (request as http.AbortableRequest).abortTrigger!.then(
            (_) => aborted.complete(),
          ),
        );
        requested.complete();
        return response.future;
      }),
    );
    final subscription = client
        .events(
          ReplayCursor(
            conversationId: ConversationId('c'),
            sequence: Counter('0'),
          ),
        )
        .listen((_) => fail('canceled request cannot deliver a late event'));
    try {
      await requested.future;
      await subscription.cancel().timeout(const Duration(seconds: 2));
      await aborted.future.timeout(const Duration(seconds: 2));
      response.complete(http.StreamedResponse(bytes.stream, 200));
      await canceled.future.timeout(const Duration(seconds: 2));
    } finally {
      if (!response.isCompleted) {
        response.complete(http.StreamedResponse(bytes.stream, 200));
      }
      await bytes.close();
      client.close();
    }
  });

  test('quiet HTTP chat reconnect, conversation switch and close release each original stream', () async {
    final server = await HttpServer.bind(InternetAddress.loopbackIPv4, 0);
    final opened = List.generate(3, (_) => Completer<void>());
    final closed = List.generate(3, (_) => Completer<void>());
    final sockets = <Socket>[];
    var streams = 0;
    final listener = server.listen((request) async {
      expect(request.method, 'GET');
      if (request.uri.path.endsWith('/events')) {
        final index = streams++;
        final id = index < 2 ? 'c' : 'd';
        expect(request.uri.queryParameters['conversation_id'], id);
        expect(
          request.headers.value('last-event-id'),
          encodeCursor(
            ReplayCursor(
              conversationId: ConversationId(id),
              sequence: Counter('0'),
            ),
          ),
        );
        sockets.add(await quietResponse(request, closed[index]));
        opened[index].complete();
      } else {
        final path = request.uri.pathSegments;
        final id = path[path.length - 2];
        final cursor = {'conversation_id': id, 'sequence': '0'};
        request.response.headers.contentType = ContentType.json;
        request.response.write(
          jsonEncode(
            path.last == 'snapshot'
                ? {
                    'session': {
                      'conversation_id': id,
                      'project_id': 'p',
                      'archived': false,
                      'last_human_interaction_ms': '1',
                    },
                    'cursor': cursor,
                    'revision': '1',
                    'pending_questions': <Object?>[],
                  }
                : {
                    'direction': 'backward',
                    'as_of': cursor,
                    'items': <Object?>[],
                  },
          ),
        );
        await request.response.close();
      }
    });
    final client = IronloomClient(
      ServerConnection(Uri.parse('http://127.0.0.1:${server.port}/')),
      http.Client(),
    );
    final chat = ChatConnection(client, MemoryCommandJournal());
    try {
      await chat.connect(ConversationId('c'));
      await opened[0].future.timeout(const Duration(seconds: 2));
      await chat.reconnect().timeout(const Duration(seconds: 2));
      await closed[0].future.timeout(const Duration(seconds: 2));
      await opened[1].future.timeout(const Duration(seconds: 2));
      await chat
          .connect(ConversationId('d'))
          .timeout(const Duration(seconds: 2));
      await closed[1].future.timeout(const Duration(seconds: 2));
      await opened[2].future.timeout(const Duration(seconds: 2));
      await chat.close().timeout(const Duration(seconds: 2));
      await closed[2].future.timeout(const Duration(seconds: 2));
      expect(streams, 3);
      expect(chat.interruption, isNull);
    } finally {
      client.close();
      for (final socket in sockets) {
        socket.destroy();
      }
      await server.close(force: true);
      await chat.close();
      await listener.cancel();
    }
  });
}
