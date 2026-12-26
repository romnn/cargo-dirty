# Changelog

## Unreleased

- **`cargo dirty run` and `cargo dirty test` show everything the program prints.** Once the build is
  done, both streams are copied through as they are, stderr, prompts and bytes that are no text
  included.
- **`cargo dirty clippy` reports the same reasons and counts as `cargo dirty check`,** and a program
  gets no flag that you did not type, as in `cargo dirty run input.txt`.
- **Every rebuilt crate has a reason.** One without an earlier build says that this combination of
  version, features, flags and profile is new.
- **`--explain` names every changed crate** with the crates that follow from it, not only the first.
- **`--deep` works with cargo 1.100 and later.**
- **`cargo dirty doc` lists the crates it documents.**
- **What cargo waits for is shown,** such as another build that holds the lock or a download.
- **Each compiler error is printed once,** in the format `--message-format` asks for.
- **`--color`, `NO_COLOR` and the terminal decide about colors.** Pipes and files get plain text.
- **Build scripts no longer print into the summary,** since cargo runs with `-v` instead of `-vv`.
