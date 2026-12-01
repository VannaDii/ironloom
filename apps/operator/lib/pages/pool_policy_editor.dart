import 'package:flutter/material.dart';
import 'package:ironloom_client/ironloom_client.dart';

import '../widgets.dart';

/// Edits existing installation pool policy without inventing capacity or defaults.
class PoolPolicyEditor extends StatefulWidget {
  const PoolPolicyEditor({
    super.key,
    required this.pool,
    this.value,
    required this.onSave,
  });
  final DeviceId pool;
  final PoolPolicyConfiguration? value;
  final Future<void> Function(PoolPolicyConfiguration?) onSave;
  @override
  State<PoolPolicyEditor> createState() => _PoolPolicyEditorState();
}

class _PoolPolicyEditorState extends State<PoolPolicyEditor> {
  final headroom = TextEditingController();
  final concurrency = TextEditingController();
  final age = TextEditingController();
  String? error;
  bool saving = false;
  @override
  void initState() {
    super.initState();
    _read();
  }

  @override
  void didUpdateWidget(covariant PoolPolicyEditor oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.value != widget.value) _read();
  }

  void _read() {
    headroom.text = widget.value?.headroomBytes.toJson() ?? '';
    concurrency.text = widget.value?.concurrency.toJson() ?? '';
    age.text = widget.value?.observationMaxAgeMs.toJson() ?? '';
  }

  @override
  void dispose() {
    headroom.dispose();
    concurrency.dispose();
    age.dispose();
    super.dispose();
  }

  Future<void> _save({bool remove = false}) async {
    setState(() {
      saving = true;
      error = null;
    });
    try {
      await widget.onSave(
        remove
            ? null
            : PoolPolicyConfiguration(
                poolId: widget.pool,
                headroomBytes: Counter(headroom.text.trim()),
                concurrency: Counter(concurrency.text.trim()),
                observationMaxAgeMs: Counter(age.text.trim()),
              ),
      );
    } catch (failure) {
      if (mounted) setState(() => error = failure.toString());
    } finally {
      if (mounted) setState(() => saving = false);
    }
  }

  @override
  Widget build(BuildContext context) => Card(
    child: Padding(
      padding: const EdgeInsets.all(12),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text('Shared pool ${widget.pool.value}'),
          if (widget.value == null)
            const Notice(
              'Pool policy is not configured. Local use requires explicit policy; remote profiles are unaffected.',
            ),
          const Text(
            'These settings apply to the shared physical pool across projects and aliases. They do not report capacity or guarantee model fit.',
          ),
          TextField(
            controller: headroom,
            enabled: !saving,
            keyboardType: TextInputType.number,
            decoration: const InputDecoration(
              labelText: 'Pool headroom (bytes)',
            ),
          ),
          TextField(
            controller: concurrency,
            enabled: !saving,
            keyboardType: TextInputType.number,
            decoration: const InputDecoration(
              labelText: 'Shared pool concurrency',
            ),
          ),
          TextField(
            controller: age,
            enabled: !saving,
            keyboardType: TextInputType.number,
            decoration: const InputDecoration(
              labelText: 'Observation maximum age (milliseconds)',
            ),
          ),
          if (error != null) Notice(error!),
          Wrap(
            spacing: 8,
            children: [
              FilledButton(
                onPressed: saving ? null : _save,
                child: const Text('Save pool policy'),
              ),
              if (widget.value != null)
                TextButton(
                  onPressed: saving ? null : () => _save(remove: true),
                  child: const Text('Remove pool policy'),
                ),
            ],
          ),
        ],
      ),
    ),
  );
}
