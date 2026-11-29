/// The one tappable wrapper: focus, hover, press, Enter/Space and Semantics.
library;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import 'tokens.dart';

class Tappable extends StatefulWidget {
  const Tappable({
    super.key,
    required this.child,
    required this.onTap,
    this.onSecondaryTap,
    this.onLongPress,
    this.semanticLabel,
    this.tooltip,
    this.borderRadius,
    this.hoverColor,
    this.focusRing = true,
    this.toggled,
    this.checked,
    this.link = false,
  });

  final Widget child;

  /// Null disables the control: no focus, no hover, no activation.
  final VoidCallback? onTap;
  final VoidCallback? onSecondaryTap;
  final VoidCallback? onLongPress;
  final String? semanticLabel;
  final String? tooltip;
  final BorderRadius? borderRadius;

  /// The hover fill; the theme's by default.
  final Color? hoverColor;

  final bool focusRing;

  /// Switch semantics; the control is then not announced as a button.
  final bool? toggled;

  /// Checkbox semantics.
  final bool? checked;

  /// Link semantics in place of button.
  final bool link;

  @override
  State<Tappable> createState() => _TappableState();
}

class _TappableState extends State<Tappable> {
  bool _focusRing = false;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final live = widget.onTap != null;
    final ring = t.bw * 2;
    final radius = widget.borderRadius;

    Widget out = FocusableActionDetector(
      enabled: live,
      mouseCursor: live ? SystemMouseCursors.click : MouseCursor.defer,
      onShowFocusHighlight: (v) => setState(() => _focusRing = v),
      shortcuts: const {
        SingleActivator(LogicalKeyboardKey.enter): ActivateIntent(),
        SingleActivator(LogicalKeyboardKey.space): ActivateIntent(),
      },
      actions: {
        ActivateIntent: CallbackAction<ActivateIntent>(
          onInvoke: (_) => widget.onTap?.call(),
        ),
      },
      child: Stack(
        fit: StackFit.passthrough,
        clipBehavior: Clip.none,
        children: [
          InkWell(
            canRequestFocus: false,
            onTap: widget.onTap,
            onSecondaryTap: live ? widget.onSecondaryTap : null,
            onLongPress: live ? widget.onLongPress : null,
            borderRadius: radius,
            hoverColor: widget.hoverColor,
            child: widget.child,
          ),
          if (_focusRing && widget.focusRing)
            Positioned.fill(
              left: -ring * 1.5,
              top: -ring * 1.5,
              right: -ring * 1.5,
              bottom: -ring * 1.5,
              child: IgnorePointer(
                child: DecoratedBox(
                  key: const Key('tappable-focus-ring'),
                  decoration: BoxDecoration(
                    borderRadius: BorderRadius.circular(
                      (radius?.topLeft.x ?? 0) + ring * 1.5,
                    ),
                    border: Border.all(color: t.accent, width: ring),
                  ),
                ),
              ),
            ),
        ],
      ),
    );

    out = Semantics(
      button: !widget.link && widget.toggled == null && widget.checked == null,
      link: widget.link,
      toggled: widget.toggled,
      checked: widget.checked,
      enabled: live,
      label: widget.semanticLabel,
      onTap: widget.onTap,
      excludeSemantics: widget.semanticLabel != null,
      container: widget.semanticLabel != null,
      child: out,
    );
    if (widget.tooltip != null) {
      out = Tooltip(message: widget.tooltip, child: out);
    }
    return out;
  }
}
