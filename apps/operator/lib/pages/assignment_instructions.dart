import 'dart:async';

import 'package:flutter/material.dart';
import 'package:ironloom_client/ironloom_client.dart';

import '../widgets.dart';

class AssignmentInstructions extends StatefulWidget {
  const AssignmentInstructions({
    super.key,
    required this.client,
    required this.assignment,
  });
  final IronloomClient client;
  final AssignmentId assignment;
  @override
  State<AssignmentInstructions> createState() => _AssignmentInstructionsState();
}

class _AssignmentInstructionsState extends State<AssignmentInstructions> {
  List<InstructionCopy> copies = [];
  String? error;
  StreamSubscription<InstructionCopiesProjection>? subscription;
  Counter? watermark;
  int epoch = 0;
  bool watching = false;
  @override
  void didUpdateWidget(covariant AssignmentInstructions old) {
    super.didUpdateWidget(old);
    if (old.assignment.value != widget.assignment.value ||
        old.client != widget.client) {
      ++epoch;
      copies = [];
      error = null;
      watching = false;
      watermark = null;
      unawaited(subscription?.cancel());
      subscription = null;
    }
  }

  @override
  void dispose() {
    ++epoch;
    unawaited(subscription?.cancel());
    super.dispose();
  }

  Future<void> load() async {
    final generation = ++epoch;
    unawaited(subscription?.cancel());
    subscription = null;
    if (!mounted || generation != epoch) return;
    setState(() {
      error = null;
      watching = true;
    });
    subscription = widget.client
        .instructionCopyUpdates(widget.assignment, after: watermark)
        .listen(
          (value) {
            if (!mounted || generation != epoch) return;
            setState(() {
              copies = value.copies;
              watermark = value.watermark;
              error = null;
            });
          },
          onError: (Object failure) {
            if (!mounted || generation != epoch) return;
            setState(() {
              error = displayError(failure);
              watching = false;
              if (failure is ApiFailure &&
                  [401, 403].contains(failure.status)) {
                copies = [];
                watermark = null;
              }
              if (failure is ApiFailure && failure.requiresResync) {
                watermark = null;
              }
            });
          },
          onDone: () {
            if (!mounted || generation != epoch || !watching) return;
            setState(() {
              watching = false;
              error ??= 'Updates disconnected. Reconnect to continue.';
            });
          },
          cancelOnError: true,
        );
  }

  @override
  Widget build(BuildContext context) => Section(
    'Active instruction copies',
    children: [
      const Text(
        'Acknowledgment confirms the worker reached a controllable boundary. It does not claim an in-flight inference has consumed an edit.',
      ),
      AsyncAction(
        key: ValueKey(widget.assignment.value),
        label: watermark == null
            ? 'Read active instruction copies'
            : 'Reconnect instruction updates',
        action: load,
      ),
      if (error != null) Notice(error!, error: true),
      for (final copy in copies)
        ExpansionTile(
          title: Text(copy.instructionId.value),
          subtitle: Text(
            copy.acknowledgedRevision.compareTo(copy.revision) < 0
                ? 'Revision ${copy.revision}: worker update pending (acknowledged ${copy.acknowledgedRevision})'
                : 'Revision ${copy.revision}: acknowledged by worker',
          ),
          children: [SelectableText(copy.content)],
        ),
    ],
  );
}
