import 'package:ironloom_client/ironloom_client.dart';
import 'package:test/test.dart';

Map<String, Object?> target() => {
  'repository': 'owner/output',
  'credential_id': 'selected',
  'branch': 'delivery/task',
  'base_branch': 'main',
};
void main() {
  test(
    'explicit publication target validates exact references and project scope',
    () {
      final value = PublicationDestination.fromJson(target());
      expect(value.repository.value, 'owner/output');
      for (final entry in {
        'repository': 'https://github.com/owner/output',
        'credential_id': '',
        'branch': 'HEAD:main',
        'base_branch': '.hidden/main',
      }.entries) {
        expect(
          () => PublicationDestination.fromJson({
            ...target(),
            entry.key: entry.value,
          }),
          throwsA(isA<ValidationErrors>()),
        );
      }
      final publication = ProjectPublication(destination: value);
      expect(
        () => ConfigurationCommand(
          commandId: CommandId('save'),
          expectedRevision: Counter('1'),
          changes: ConfigurationChange(publication: publication),
        ),
        throwsA(isA<ValidationErrors>()),
      );
      final command = ConfigurationCommand(
        commandId: CommandId('save'),
        projectId: ProjectId('project'),
        expectedRevision: Counter('1'),
        changes: ConfigurationChange(publication: publication),
      );
      expect(command.toJson()['changes'], contains('publication'));
      expect(
        ProjectPublication.fromJson({'destination': null}).destination,
        isNull,
      );
    },
  );
}
