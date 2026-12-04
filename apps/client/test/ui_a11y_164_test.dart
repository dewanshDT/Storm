import 'dart:ui' show CheckedState;

import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:storm/ui/buttons.dart';
import 'package:storm/ui/theme.dart';
import 'package:storm/ui/widgets.dart';

Widget _host(Widget child) => MaterialApp(
  theme: StormTheme.dark(),
  home: Scaffold(
    body: Align(alignment: Alignment.topLeft, child: child),
  ),
);

void main() {
  group('StormToggle', () {
    Future<void> pump(
      WidgetTester tester,
      bool Function() get,
      void Function(bool) set,
    ) => tester.pumpWidget(
      _host(
        StatefulBuilder(
          builder: (c, setState) => StormToggle(
            value: get(),
            onChanged: (v) => setState(() => set(v)),
          ),
        ),
      ),
    );

    testWidgets('Tab focuses, Space and Enter toggle, ring shows', (
      tester,
    ) async {
      var on = false;
      await pump(tester, () => on, (v) => on = v);
      await tester.sendKeyEvent(LogicalKeyboardKey.tab);
      await tester.pump();
      expect(find.byKey(const Key('tappable-focus-ring')), findsOneWidget);
      await tester.sendKeyEvent(LogicalKeyboardKey.space);
      await tester.pump();
      expect(on, isTrue);
      await tester.sendKeyEvent(LogicalKeyboardKey.enter);
      await tester.pump();
      expect(on, isFalse);
    });

    testWidgets('announces toggled state', (tester) async {
      final h = tester.ensureSemantics();
      await tester.pumpWidget(
        _host(
          StormToggle(value: true, onChanged: (_) {}, semanticLabel: 'Sync'),
        ),
      );
      expect(
        tester.getSemantics(find.bySemanticsLabel('Sync')),
        matchesSemantics(
          label: 'Sync',
          hasToggledState: true,
          isToggled: true,
          hasEnabledState: true,
          isEnabled: true,
          hasTapAction: true,
        ),
      );
      h.dispose();
    });
  });

  group('StormCheckbox', () {
    testWidgets('Tab focus, Space/Enter, checked semantics', (tester) async {
      final h = tester.ensureSemantics();
      var on = false;
      await tester.pumpWidget(
        _host(
          StatefulBuilder(
            builder: (c, setState) => StormCheckbox(
              value: on,
              semanticLabel: 'Agree',
              onChanged: (v) => setState(() => on = v),
            ),
          ),
        ),
      );
      await tester.sendKeyEvent(LogicalKeyboardKey.tab);
      await tester.pump();
      expect(find.byKey(const Key('tappable-focus-ring')), findsOneWidget);
      await tester.sendKeyEvent(LogicalKeyboardKey.space);
      await tester.pump();
      expect(on, isTrue);
      expect(
        tester.getSemantics(find.bySemanticsLabel('Agree')),
        matchesSemantics(
          label: 'Agree',
          hasCheckedState: true,
          isChecked: true,
          hasEnabledState: true,
          isEnabled: true,
          hasTapAction: true,
        ),
      );
      await tester.sendKeyEvent(LogicalKeyboardKey.enter);
      await tester.pump();
      expect(on, isFalse);
      h.dispose();
    });

    testWidgets(
      'StormCheckboxRow is one focus stop and toggles from the label',
      (tester) async {
        var on = false;
        await tester.pumpWidget(
          _host(
            SizedBox(
              width: 300,
              child: StatefulBuilder(
                builder: (c, setState) => StormCheckboxRow(
                  value: on,
                  onChanged: (v) => setState(() => on = v),
                  child: const Text('Include diagnostics'),
                ),
              ),
            ),
          ),
        );
        await tester.tap(find.text('Include diagnostics'));
        await tester.pump();
        expect(on, isTrue);
        await tester.sendKeyEvent(LogicalKeyboardKey.tab);
        await tester.sendKeyEvent(LogicalKeyboardKey.space);
        await tester.pump();
        expect(on, isFalse);
      },
    );
  });

  testWidgets('StormCheckboxRow exposes one checked node', (tester) async {
    final h = tester.ensureSemantics();
    await tester.pumpWidget(
      _host(
        StormCheckboxRow(
          value: true,
          onChanged: (_) {},
          child: const Text('Include diagnostics'),
        ),
      ),
    );
    final checked = find.semantics.byPredicate(
      (n) => n.flagsCollection.isChecked == CheckedState.isTrue,
    );
    expect(checked, findsOneWidget);
    h.dispose();
  });

  testWidgets('StormCard fires onSecondaryTap without onTap', (tester) async {
    var taps = 0;
    await tester.pumpWidget(
      _host(
        StormCard(
          onSecondaryTap: () => taps++,
          child: const SizedBox(width: 80, height: 40, key: Key('card')),
        ),
      ),
    );
    await tester.tap(find.byKey(const Key('card')), buttons: kSecondaryButton);
    expect(taps, 1);
  });
}
