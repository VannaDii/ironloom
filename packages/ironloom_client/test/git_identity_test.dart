import 'package:ironloom_client/ironloom_client.dart';
import 'package:test/test.dart';

void main() {
  test('setup requires explicit exact Git identity without host defaults', () {
    final selected = GitIdentity(
      name: 'Operator Selected',
      email: 'selected@example.invalid',
    );
    final setup = FactorySetup(
      gitIdentity: selected,
      lessonHandling: LessonHandling.projectOnly,
      deliveryConfirmed: true,
      publishBranch: false,
      merge: false,
      deploy: false,
    );
    expect(
      FactorySetup.fromJson(setup.toJson()).gitIdentity.toJson(),
      selected.toJson(),
    );
    final missing = setup.toJson()..remove('git_identity');
    expect(
      () => FactorySetup.fromJson(missing),
      throwsA(isA<ValidationErrors>()),
    );
    for (final value in [
      '',
      ' selected',
      'selected ',
      'x<y',
      'x>y',
      'x\ny',
      'x\ry',
      'x\u0000y',
    ]) {
      expect(
        () => GitIdentity(name: value, email: selected.email),
        throwsA(isA<ValidationErrors>()),
      );
      expect(
        () => GitIdentity(name: selected.name, email: value),
        throwsA(isA<ValidationErrors>()),
      );
    }
    expect(
      () => GitIdentity.fromJson({...selected.toJson(), 'date': 'now'}),
      throwsA(isA<ValidationErrors>()),
    );
  });
}
