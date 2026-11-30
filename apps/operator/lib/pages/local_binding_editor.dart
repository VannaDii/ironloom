import 'package:flutter/material.dart';
import 'package:ironloom_client/ironloom_client.dart';

import '../widgets.dart';

class LocalBindingEditor extends StatefulWidget {
  const LocalBindingEditor({
    super.key,
    required this.client,
    this.project,
    this.initial,
  });
  final IronloomClient client;
  final ProjectId? project;
  final LocalModelBinding? initial;
  @override
  State<LocalBindingEditor> createState() => LocalBindingEditorState();
}

class LocalBindingEditorState extends State<LocalBindingEditor> {
  final fields = <String, TextEditingController>{};
  final weights = <String>{};
  List<ModelFileMetadata> files = [];
  String? tokenizer, template;
  ActorId? after;
  bool draft = false, cache = false;
  int epoch = 0;
  bool unavailable = false;
  @override
  void initState() {
    super.initState();
    final initial = widget.initial;
    final options = initial?.options;
    final values = {
      'Inventory ID': initial?.inventoryId.value,
      'Context tokens': options?.contextTokens.toJson(),
      'Concurrent requests': options?.concurrency.toJson(),
      'Total memory allowance in bytes (optional)': options
          ?.memoryAllowanceBytes
          ?.toJson(),
      'Accelerator IDs': options?.accelerators.map((v) => v.value).join(', '),
      'Draft model ID': options?.draft?.modelId.value,
      'Draft revision': options?.draft?.revision.value,
      'Draft checkpoint hash': options?.draft?.checkpointHash.value,
      'Draft quantization': options?.draft?.quantization?.value,
      'Draft weight bytes': options?.draft?.weightBytes?.toJson(),
      'Cache ID': options?.cache?.cacheId.value,
      'Cache conversation ID': options?.cache?.conversationId.value,
      'Cache owner ID': options?.cache?.owner.value,
      'Cache capacity bytes': options?.cache?.capacityBytes?.toJson(),
    };
    for (final entry in values.entries) {
      fields[entry.key] = TextEditingController(text: entry.value);
    }
    fields['Inventory ID']!.addListener(invalidate);
    weights.addAll(initial?.weights ?? []);
    tokenizer = initial?.tokenizer;
    template = initial?.template;
    draft = options?.draft != null;
    cache = options?.cache != null;
  }

  void invalidate() => setState(() {
    ++epoch;
    files = [];
    weights.clear();
    tokenizer = template = null;
    after = null;
    unavailable = false;
  });

  @override
  void didUpdateWidget(covariant LocalBindingEditor oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.project?.value != widget.project?.value) invalidate();
  }

  @override
  void dispose() {
    for (final field in fields.values) {
      field.dispose();
    }
    super.dispose();
  }

  String text(String name) => fields[name]!.text.trim();
  Counter? count(String name) =>
      text(name).isEmpty ? null : Counter(text(name));
  LocalModelBinding? binding() {
    if (text('Inventory ID').isEmpty) return null;
    if (unavailable) {
      throw StateError(
        'Refresh access to the selected inventory before saving.',
      );
    }
    return LocalModelBinding(
      inventoryId: ActorId(text('Inventory ID')),
      weights: weights.toList(),
      tokenizer: tokenizer,
      template: template,
      options: EngineLoadOptions(
        memoryAllowanceBytes: count(
          'Total memory allowance in bytes (optional)',
        ),
        contextTokens: Counter(text('Context tokens')),
        concurrency: Counter(text('Concurrent requests')),
        accelerators: [
          for (final value in text(
            'Accelerator IDs',
          ).split(',').map((v) => v.trim()).where((v) => v.isNotEmpty))
            ActorId(value),
        ],
        draft: draft
            ? DraftModel(
                modelId: ActorId(text('Draft model ID')),
                revision: ActorId(text('Draft revision')),
                checkpointHash: ActorId(text('Draft checkpoint hash')),
                quantization: text('Draft quantization').isEmpty
                    ? null
                    : ActorId(text('Draft quantization')),
                weightBytes: count('Draft weight bytes'),
              )
            : null,
        cache: cache
            ? ContextCache(
                cacheId: ActorId(text('Cache ID')),
                conversationId: ConversationId(text('Cache conversation ID')),
                owner: OperatorId(text('Cache owner ID')),
                capacityBytes: count('Cache capacity bytes'),
              )
            : null,
      ),
    );
  }

  Future<void> load({bool more = false}) async {
    final generation = ++epoch;
    final inventory = ActorId(text('Inventory ID'));
    final project = widget.project;
    final continuation = more ? after : null;
    try {
      final result = await widget.client.modelFiles(
        ModelFilesQuery(
          projectId: project,
          inventoryId: inventory,
          after: continuation,
          limit: Counter('50'),
        ),
      );
      if (!mounted || epoch != generation) return;
      if (result.inventoryId?.value != inventory.value) {
        throw StateError('Inventory response does not match the selection.');
      }
      setState(() {
        unavailable = false;
        files = more ? [...files, ...result.files] : result.files;
        after = result.nextAfter;
      });
    } catch (_) {
      if (mounted && epoch == generation) {
        setState(() {
          unavailable = true;
          files = [];
          weights.clear();
          tokenizer = template = null;
          after = null;
        });
      }
      rethrow;
    }
  }

  Widget field(String name) => Padding(
    padding: const EdgeInsets.only(bottom: 12),
    child: TextField(
      controller: fields[name],
      decoration: InputDecoration(labelText: name),
    ),
  );

  Widget fileChoice(
    String label,
    String? selected,
    ValueChanged<String?> change,
  ) => DropdownButtonFormField<String>(
    key: ValueKey('$label:$selected:${files.length}'),
    initialValue: selected,
    isExpanded: true,
    decoration: InputDecoration(labelText: label),
    items: [
      const DropdownMenuItem(value: '', child: Text('None / embedded')),
      for (final path in {?selected, ...files.map((file) => file.path)})
        DropdownMenuItem(value: path, child: Text(path)),
    ],
    onChanged: unavailable
        ? null
        : (value) => setState(() => change(value == '' ? null : value)),
  );

  @override
  Widget build(BuildContext context) => Column(
    crossAxisAlignment: CrossAxisAlignment.stretch,
    children: [
      const Text(
        'Choose a verified inventory and each weight file explicitly. No checkpoint is selected automatically.',
      ),
      field('Inventory ID'),
      AsyncAction(label: 'Load inventory files', action: () => load()),
      if (unavailable)
        const Notice(
          'Inventory files are unavailable. Refresh access before saving.',
        ),
      for (final path in {...weights, ...files.map((file) => file.path)})
        CheckboxListTile(
          title: Text(path),
          value: weights.contains(path),
          onChanged: unavailable
              ? null
              : (selected) => setState(() {
                  selected! ? weights.add(path) : weights.remove(path);
                }),
        ),
      if (after != null)
        AsyncAction(
          label: 'More inventory files',
          action: () => load(more: true),
        ),
      fileChoice('Tokenizer file', tokenizer, (value) => tokenizer = value),
      fileChoice('Chat template file', template, (value) => template = value),
      field('Context tokens'),
      field('Concurrent requests'),
      field('Total memory allowance in bytes (optional)'),
      const Text(
        'Total reservation for this exact model, engine, files and load settings. Includes weights, draft, cache and overhead. Empty uses complete estimates only. This is not measured fit; pool headroom is separate.',
      ),
      field('Accelerator IDs'),
      SwitchListTile(
        title: const Text('Use a draft model'),
        value: draft,
        onChanged: (value) => setState(() => draft = value),
      ),
      if (draft)
        for (final name in [
          'Draft model ID',
          'Draft revision',
          'Draft checkpoint hash',
          'Draft quantization',
          'Draft weight bytes',
        ])
          field(name),
      SwitchListTile(
        title: const Text('Use an isolated context cache'),
        value: cache,
        onChanged: (value) => setState(() => cache = value),
      ),
      if (cache)
        for (final name in [
          'Cache ID',
          'Cache conversation ID',
          'Cache owner ID',
          'Cache capacity bytes',
        ])
          field(name),
    ],
  );
}
