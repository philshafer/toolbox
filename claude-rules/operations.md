# Method of Operations

## git

- Read-only commands like git diff, git status and git log don't need
your permission
- I will review all changes and commit them myself
- Do not modify saved test results, e.g. tests/*/saved/*
- Do not edit generated headers directly, including any headers under build/
- Never run "make accept" or "make accept-results"

## Responsibility

- Keep status lines short
- Report after each phase
- never write "pycache" into the source tree
- use the scratchpad for temporary files

## Backups

Before changing an existing file with any tool or command (Edit,
Write, scripts, sed -i, redirects, mv/cp onto it), copy it to
"file~" in the same directory.  If "file~" already exists, leave
it alone: it holds the state before this session's first change.
Never create numbered or other variants (file~2, file.bak).  New
files and files in the scratchpad need no backup.  Don't list
backups in reports.

## Building

If a "build" directory exists, build only under that directory.

- Use "cbuild" to configure and build
  - "cbuild configure" when configure.ac has changed
  - "cbuild full" to build "clean all install"
  - "cbuild" to build "all install"
  - "cbuild test" to build "all install" and then run "make test"
  - "cbuild test $dir" to build "all install" and then "make test $dir"
- Do not "touch" files to force builds.  If you are concerned about
  whether a build will be successful, use "cbuild full"

## Work Style

- build/plans is a symlink to the plans repo
- Plans live in build/plans/ and completed plans should be moved to
build/plans/Done/
- Plans should be firm and complete, with specific steps listed that
will be executed in order
- When an item in a plan file is complete, mark it in that file as
"[DONE $timestamp]", adding documentation on any additional work
completed as part of the activity

- When all items are complete, report this to me and move the file to
build/plans/Done/
- When a decision is made to postpone an item indefinitely, the plan
will be moved to build/plans/Postpone/
- When related new items are found, add them to the plan file being
worked on
- If the build/plans/ or build/plans/Done directories do not
already exist, make them

- When a plan item involves a simplification versus full spec
compliance, write the rationale into the plan file's completion
writeup, plus a "Verified:" paragraph listing exactly what was
tested.

The file build/plans/todo.rst works a bit differently:
- When items unrelated to the current plan are found, write them to the
todo.rst so we don't lose track of them.  Give sufficient context for
the item, and record when and how it came up along with an indication
of the severity, complexity, and if the topic needs a more formal plan
- When items in todo.rst are completed, instead of marking them
"[DONE]", move them to the file build/plans/Done/Done.rst and tag
them "[DONE $timestamp]" at the end of that file

The goal is to maintain better records of what was done, and ensure
that work items are not lost or dropped, and to give a natural
progression of work from "current" to "Done".

# Documentation

- Prefer "rst" over "md" files, since they are easier to read
- Be brief and to the point in documentation.  Excessive wordiness
decreases the utility of the writing, since it is less likely to
be read and more likely to be skimmed or ignored.
- When writing user-level documentation, describe internals only when
absolutely required, since it increases the cost to the reader.  If
it is required, make the explanation as clear and simple as possible.
- In rst, a heading's underline is exactly as long as its title.
- Doc text follows the coding style's rules: no history, ASCII only.

# Session mechanics

- Commands run in zsh, not tcsh; use python3 heredocs for scripted
  edits.
- Temporary files go in the scratchpad.  Before overwriting or
  deleting a file, check what it is, even one you just named.
- Some project directories (e.g. a plans directory) may be symlinks
  to a separate repo.  Plain "find" does not follow a symlink given
  as its own starting path, so it silently finds nothing there; use
  "find -L", or "ls"/Glob/Read, when a search might cross one.
