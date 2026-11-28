import 'package:flutter/material.dart';
import 'package:ironloom_client/ironloom_client.dart';

import '../widgets.dart';

class PinnedFiles extends StatefulWidget {
  const PinnedFiles({
    super.key,
    required this.client,
    this.project,
    this.inventory,
    this.host,
    this.repository,
    this.revision,
  });
  final IronloomClient client;
  final ProjectId? project;
  final ActorId? inventory, host, repository, revision;
  @override
  State<PinnedFiles> createState() => _PinnedFilesState();
}

class _PinnedFilesState extends State<PinnedFiles> {
  List<ModelFileMetadata> files = [];
  ActorId? after;
  int epoch = 0;
  @override
  void didUpdateWidget(covariant PinnedFiles oldWidget) {
    super.didUpdateWidget(oldWidget);
    if ((
          oldWidget.project?.value,
          oldWidget.inventory?.value,
          oldWidget.host?.value,
          oldWidget.repository?.value,
          oldWidget.revision?.value,
        ) !=
        (
          widget.project?.value,
          widget.inventory?.value,
          widget.host?.value,
          widget.repository?.value,
          widget.revision?.value,
        )) {
      ++epoch;
      files = [];
      after = null;
    }
  }

  Future<void> load({bool more = false}) async {
    final generation = ++epoch;
    try {
      final result = await widget.client.modelFiles(
        ModelFilesQuery(
          projectId: widget.project,
          inventoryId: widget.inventory,
          host: widget.host,
          repositoryId: widget.repository,
          revision: widget.revision,
          after: more ? after : null,
          limit: Counter('50'),
        ),
      );
      if (mounted && epoch == generation) {
        setState(() {
          files = more ? [...files, ...result.files] : result.files;
          after = result.nextAfter;
        });
      }
    } catch (_) {
      if (mounted && epoch == generation) {
        setState(() {
          files = [];
          after = null;
        });
      }
      rethrow;
    }
  }

  @override
  Widget build(BuildContext context) => Column(
    crossAxisAlignment: CrossAxisAlignment.stretch,
    children: [
      AsyncAction(label: 'Read pinned files', action: () => load()),
      if (widget.inventory == null)
        const Text(
          'Publisher metadata does not verify local files. Archive contents are available after installation.',
        ),
      for (final file in files)
        SelectableText(
          '${file.path}\nBytes: ${file.bytes?.toJson() ?? 'Unknown'} · Checksum: ${file.sha256?.value ?? 'Unknown'} · Provenance: ${file.checksumProvenance.value}',
        ),
      if (after != null)
        AsyncAction(label: 'More pinned files', action: () => load(more: true)),
    ],
  );
}
