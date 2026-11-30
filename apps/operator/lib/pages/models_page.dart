import 'dart:async';

import 'package:flutter/material.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:url_launcher/url_launcher.dart';
import 'package:uuid/uuid.dart';

import '../widgets.dart';
import 'model_details.dart';

class ModelsPage extends StatefulWidget {
  const ModelsPage({
    super.key,
    required this.client,
    this.configurationRevision,
  });
  final Counter? configurationRevision;
  final IronloomClient client;
  @override
  State<ModelsPage> createState() => _ModelsPageState();
}

class _ModelsPageState extends State<ModelsPage> {
  final query = TextEditingController(),
      project = TextEditingController(),
      downloadId = TextEditingController();
  String? host, publisher, error;
  List<ModelCard> models = [];
  ActorId? after;
  final downloads = <String, DownloadProgress>{};
  final subscriptions = <String, StreamSubscription<DownloadProjection>>{};
  final watermarks = <String, Counter>{};
  final downloadTokens = <String, Object>{};
  final downloadErrors = <String, String>{};
  int downloadEpoch = 0;
  final controlling = <String>{};
  int searchGeneration = 0;
  @override
  void initState() {
    super.initState();
    query.addListener(invalidateSearch);
    project.addListener(invalidateProject);
  }

  void clearDownloadViews() {
    ++downloadEpoch;
    for (final subscription in subscriptions.values) {
      unawaited(subscription.cancel());
    }
    subscriptions.clear();
    watermarks.clear();
    downloadTokens.clear();
    downloadErrors.clear();
    downloads.clear();
  }

  void invalidateProject() {
    clearDownloadViews();
    invalidateSearch();
  }

  @override
  void didUpdateWidget(covariant ModelsPage old) {
    super.didUpdateWidget(old);
    if (old.client != widget.client ||
        old.configurationRevision?.toJson() !=
            widget.configurationRevision?.toJson()) {
      clearDownloadViews();
      ++searchGeneration;
      models = [];
      after = null;
      error = null;
    }
  }

  void invalidateSearch() {
    if (mounted) {
      setState(() {
        ++searchGeneration;
        models = [];
        after = null;
      });
    }
  }

  @override
  void dispose() {
    clearDownloadViews();
    query.dispose();
    project.dispose();
    downloadId.dispose();
    super.dispose();
  }

  ProjectId? get selectedProject =>
      project.text.trim().isEmpty ? null : ProjectId(project.text.trim());
  Future<void> search({bool more = false}) async {
    final generation = ++searchGeneration;
    final result = await widget.client.searchModels(
      SourceQuery(
        query: query.text.trim(),
        host: host == null ? null : ActorId(host!),
        publisher: publisher == null ? null : ActorId(publisher!),
        after: more ? after : null,
        limit: Counter('20'),
      ),
      project: selectedProject,
    );
    if (mounted && generation == searchGeneration) {
      setState(() {
        models = more ? [...models, ...result.models] : result.models;
        after = result.nextAfter;
        error = null;
      });
    }
  }

  Future<void> openRepository(ModelSource source) async {
    if (!await launchUrl(
      Uri.parse(source.repositoryUrl),
      mode: LaunchMode.externalApplication,
    )) {
      throw StateError('Could not open repository');
    }
  }

  Future<void> start(ModelCard model) async {
    final client = widget.client;
    final epoch = downloadEpoch;
    final value = await client.download(
      DownloadCommand(
        commandId: CommandId(const Uuid().v4()),
        projectId: selectedProject,
        host: model.source.host,
        repositoryId: model.repositoryId,
        revision: model.source.revision,
        operation: DownloadOperation.start,
      ),
    );
    if (mounted && identical(widget.client, client) && downloadEpoch == epoch) {
      setState(() => downloads[value.downloadId.value] = value);
      watchDownload(value.downloadId);
    }
  }

  void watchDownload(ActorId id) {
    final key = id.value;
    final epoch = downloadEpoch;
    final token = Object();
    downloadTokens[key] = token;
    unawaited(subscriptions.remove(key)?.cancel());
    downloadErrors.remove(key);
    bool current() =>
        mounted &&
        downloadEpoch == epoch &&
        identical(downloadTokens[key], token);
    subscriptions[key] = widget.client
        .downloadUpdates(id, after: watermarks[key])
        .listen(
          (value) {
            if (!current()) return;
            setState(() {
              downloads[key] = value.progress;
              watermarks[key] = value.watermark;
              downloadErrors.remove(key);
            });
          },
          onError: (Object failure) {
            if (!current()) return;
            setState(() {
              error = displayError(failure);
              downloadErrors[key] = displayError(failure);
              if (failure is ApiFailure && failure.requiresResync) {
                watermarks.remove(key);
              }
              if (failure is ApiFailure &&
                  [401, 403].contains(failure.status)) {
                downloads.remove(key);
                watermarks.remove(key);
                downloadTokens.remove(key);
              }
            });
          },
          onDone: () {
            if (!current()) return;
            setState(() {
              downloadErrors[key] ??=
                  'Updates disconnected. Reconnect to continue.';
            });
          },
          cancelOnError: true,
        );
  }

  Future<void> control(
    DownloadProgress value,
    DownloadOperation operation,
  ) async {
    final id = value.downloadId.value;
    final client = widget.client;
    final epoch = downloadEpoch;
    if (!controlling.add(id)) throw StateError('A download action is pending.');
    try {
      final updated = await client.download(
        DownloadCommand(
          commandId: CommandId(const Uuid().v4()),
          projectId: selectedProject,
          host: value.source.host,
          repositoryId: value.repositoryId,
          revision: value.source.revision,
          downloadId: value.downloadId,
          operation: operation,
        ),
      );
      if (mounted &&
          identical(widget.client, client) &&
          downloadEpoch == epoch) {
        watchDownload(updated.downloadId);
      }
    } finally {
      controlling.remove(id);
    }
  }

  @override
  Widget build(BuildContext context) => PageBody(
    title: 'Models & sources',
    children: [
      const Text(
        'Discovery uses source metadata. Access, engine compatibility, estimated fit and hardware qualification are separate.',
      ),
      const SizedBox(height: 16),
      Section(
        'Discover weights',
        children: [
          if (host == 'modelscope')
            const Text(
              'ModelScope exposes up to 3,000 search results. Refine the query for larger catalogs.',
            ),
          TextField(
            controller: query,
            decoration: const InputDecoration(labelText: 'Search models'),
            onSubmitted: (_) => search(),
          ),
          const SizedBox(height: 12),
          DropdownButtonFormField<String>(
            initialValue: host,
            decoration: const InputDecoration(labelText: 'Hosting source'),
            items: const [
              DropdownMenuItem(
                value: 'huggingface',
                child: Text('Hugging Face'),
              ),
              DropdownMenuItem(value: 'modelscope', child: Text('ModelScope')),
              DropdownMenuItem(value: 'kaggle', child: Text('Kaggle Models')),
            ],
            onChanged: (v) {
              host = v;
              invalidateSearch();
            },
          ),
          const SizedBox(height: 12),
          DropdownButtonFormField<String>(
            initialValue: publisher,
            decoration: const InputDecoration(
              labelText: 'Official publisher (optional)',
            ),
            items: const [
              DropdownMenuItem(value: 'Qwen', child: Text('Alibaba / Qwen')),
              DropdownMenuItem(value: 'mistralai', child: Text('Mistral')),
              DropdownMenuItem(value: 'deepseek-ai', child: Text('DeepSeek')),
            ],
            onChanged: (v) {
              publisher = v;
              invalidateSearch();
            },
          ),
          const SizedBox(height: 12),
          TextField(
            controller: project,
            decoration: const InputDecoration(
              labelText: 'Project context (optional)',
            ),
          ),
          const SizedBox(height: 12),
          Wrap(
            spacing: 8,
            children: [
              AsyncAction(label: 'Search source catalogs', action: search),
              TextButton(
                onPressed: () => setState(() {
                  ++searchGeneration;
                  publisher = null;
                  host = null;
                  models = [];
                  after = null;
                }),
                child: const Text('Clear filters'),
              ),
            ],
          ),
        ],
      ),
      ModelInventory(
        client: widget.client,
        configurationRevision: widget.configurationRevision,
        project: selectedProject,
        onRecover: (id) async {
          watchDownload(id);
        },
      ),
      if (error != null) Notice(error!, error: true),
      for (final model in models)
        Section(
          model.modelId.value,
          children: [
            Text(
              'Publisher: ${model.source.publisher.value}\nHost: ${model.source.host.value}\nRevision: ${model.source.revision.value}\nArchitecture: ${model.architecture?.value ?? 'Unknown'} · Format: ${model.format?.value ?? 'Unknown'} · Quantization: ${model.quantization?.value ?? 'Unknown'}\nDownload size: ${model.weightBytes?.toJson() ?? 'Unknown'} bytes\nLicense: ${model.source.license?.value ?? 'Review repository terms'}',
            ),
            const SizedBox(height: 12),
            Text('Access: ${model.source.access.value.replaceAll('_', ' ')}'),
            ModelAssessment(
              key: ValueKey(
                '${model.repositoryId.value}:${model.source.revision.value}',
              ),
              client: widget.client,
              model: model,
              project: selectedProject,
              configurationRevision: widget.configurationRevision,
            ),
            Wrap(
              spacing: 12,
              runSpacing: 8,
              children: [
                AsyncAction(
                  label: 'Open repository & model card',
                  icon: Icons.open_in_new,
                  action: () => openRepository(model.source),
                ),
                if ({
                  SourceAccess.termsRequired,
                  SourceAccess.awaitingApproval,
                }.contains(model.source.access))
                  AsyncAction(
                    label: 'Request access manually',
                    icon: Icons.open_in_browser,
                    action: () => openRepository(model.source),
                  ),
                AsyncAction(
                  label: 'Check access again',
                  icon: Icons.refresh,
                  action: search,
                ),
                AsyncAction(
                  label: 'Download this revision',
                  icon: Icons.download,
                  action: model.source.access == SourceAccess.accessible
                      ? () => start(model)
                      : null,
                ),
              ],
            ),
          ],
        ),
      if (after != null)
        AsyncAction(
          label: 'Load more models',
          action: () => search(more: true),
        ),
      Section(
        'Recover a download',
        children: [
          TextField(
            controller: downloadId,
            decoration: const InputDecoration(
              labelText: 'Persisted download ID',
            ),
          ),
          const SizedBox(height: 12),
          AsyncAction(
            label: 'Read saved progress',
            action: () async {
              watchDownload(ActorId(downloadId.text.trim()));
            },
          ),
        ],
      ),
      for (final download in downloads.values)
        Section(
          'Download ${download.downloadId.value}',
          children: [
            if (downloadErrors[download.downloadId.value] case final failure?)
              Notice(failure, error: true),
            if (downloadErrors.containsKey(download.downloadId.value))
              TextButton(
                onPressed: () => watchDownload(download.downloadId),
                child: const Text('Reconnect download updates'),
              ),
            Text(
              '${download.receivedBytes} / ${download.totalBytes?.toJson() ?? 'unknown'} bytes\nPinned revision: ${download.source.revision.value}\n${download.terminated
                  ? 'Transfer termination confirmed'
                  : download.cancelRequested
                  ? 'Cancellation requested; waiting for termination'
                  : 'Transfer in progress'}',
            ),
            if (download.totalBytes != null && !download.totalBytes!.isZero)
              LinearProgressIndicator(
                value:
                    (download.receivedBytes.value.toDouble() /
                            download.totalBytes!.value.toDouble())
                        .clamp(0, 1),
              ),
            Wrap(
              spacing: 12,
              children: [
                AsyncAction(
                  label: 'Cancel download',
                  action: download.terminated
                      ? null
                      : () => control(download, DownloadOperation.cancel),
                ),
                AsyncAction(
                  label: 'Resume same revision',
                  action: () => control(download, DownloadOperation.resume),
                ),
              ],
            ),
          ],
        ),
    ],
  );
}
