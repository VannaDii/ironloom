import 'package:ironloom_client/ironloom_client.dart';
import 'package:test/test.dart';

void main() {
  test('command constructors preserve exact argv and bound UTF-8 bytes and duration', () {
    final argv = ['tool', 'one argument', '', 'line\nbreak'];
    final proposal = CommandProposal(argv: argv, timeoutMs: Counter('300000'));
    argv.clear();
    expect(proposal.argv, ['tool', 'one argument', '', 'line\nbreak']);
    expect(() => proposal.argv.add('injected'), throwsUnsupportedError);
    for (final args in [
      <String>[],
      [' \t'],
      ['tool', 'nul\u0000argument'],
      ['x' * 65537],
      ['x', 'é' * 32768],
    ]) {
      expect(
        () => CommandProposal(argv: args, timeoutMs: Counter('1')),
        throwsA(
          isA<ValidationErrors>().having(
            (e) => e.fields.single.code,
            'code',
            'bounded_command_required',
          ),
        ),
      );
    }
    expect(
      CommandProposal(argv: ['é' * 32768], timeoutMs: Counter('1')).argv,
      hasLength(1),
    );
    for (final duration in ['0', '300001']) {
      expect(
        () => CommandProposal(argv: ['tool'], timeoutMs: Counter(duration)),
        throwsA(
          isA<ValidationErrors>().having(
            (e) => e.fields.single.code,
            'code',
            'bounded_duration_required',
          ),
        ),
      );
    }
  });
}
