class Button extends StatelessWidget {
  const Button({super.key});
}

class Option<T> {
  const Option();
}

class Chips<T> extends StatelessWidget {
  const Chips({super.key});
}

class _Private extends StatelessWidget {
  const _Private();
}

class Unused extends StatefulWidget {
  const Unused({super.key});
}

final class Sealed extends ConsumerWidget {
  const Sealed({super.key});
}

Widget internal() => const Button();
