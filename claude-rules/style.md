---
paths:
  - "**/*.c"
  - "**/*.h"
  - "**/*.y"
  - "**/*.l"
---

Apply these conventions to all C code in this session.  When in
doubt, read the code around the change and match it.

# Philosophy

Most of a program's life is maintenance, so write for the next
reader.  Code should be quick to scan, easy to search with grep,
and look like it was written right the first time.  Consistent
naming and layout are part of how that works, not decoration.

- Readability beats cleverness and beats brevity.
- Names should grep well: "xs_name" finds one thing, "name" finds
  a thousand.
- No sign of history in the source.  The repo log holds history;
  the code and comments describe how things work now and why.
- Use 7-bit ASCII only in source and doc files.  (gettext .po
  catalogs are the exception.)

# Layout

- Indent by 4 per level.  Existing files contain hard tabs at
  8-column stops (from emacs); always display them at width 8 and
  don't reflow untouched lines just to change tabs.  New code uses
  spaces.
- Stay within 80 columns where it helps readability.
- No trailing whitespace.
- One blank line between functions.  Use blank lines inside a
  function to separate distinct steps, and after a run of
  declarations.
- Blank lines are not needed if the next line tests the initial value:

```
    char *cp = malloc(1);
    if (cp == NULL)
        err(1, "no way");
```

In comparison, here "mass" is passed to a function, not tested:

```
    massive_struct_t mass = { 0 };

    if (mass_init(&mass) == 0)
        return NULL;
```

- Don't align "=" or names in columns.  The alignment breaks as soon
  as a longer entry is added.  Aligning trailing comments on struct
  fields and #define lines is fine, but don't move comments on lines
  not otherwise changed just to get alignment.
- Space after a cast's close paren: "(int) nlen", "(void) foo(xop)".
- "*" goes with the name: "char *cp", "xo_stack_t *xsp".
- Use "sizeof(*xsp)" (with parens), and prefer sizing by the
  variable over sizing by the type.
- Bit flags are written "(1<<3)" or "XOF_BIT(3)", with no spaces.

# Function definitions and prototypes

Return type (and "static", "inline") on its own line.  The name
starts the next line, followed by one space and the "(".
Continuation lines of the argument list line up after the "(".
The function's open brace is on its own line.

```
static ssize_t
xo_decimal_fixup (char *cp, ssize_t len)
{
    ...
}
```

Prototypes in headers use the same two-line form.  Calls have no
space before the paren: "xo_failure(xop, ...)".

Function pointer typedefs end in "_func_t":
"typedef int (*xo_flush_func_t)(void *);".

# Statements and braces

- if/else/for/while/switch: open brace on the same line.
- The body always goes on its own line, however short.  This keeps
  breakpoints usable and the flow visible.

```
    if (len == 0)
        return len;
```

- Leave out braces on single-statement bodies.
- As a statement, use "x += 1;" / "x -= 1;" instead of "x++;" /
  "x--;".  "++" is fine in a for loop's update clause and as a side
  effect inside an expression ("*cp++ = c").
- Don't test assignments in conditions unless it's the idiom; set
  the value on one line and test it on the next.
- Use a short trailing comment on an "if" line to say what the
  condition means, when that isn't obvious:

```
    if (blen <= 0)              /* Already over width */
        goto done;
```

- For "} else ..." lines: if the contents of the "if"
  or "else" above this has more than three lines, add a blank line
  before the "} else ..." line, to enhance readability:

```
    if (something) {
        one();
        two();
        three();

    } else if (that) {
        four();
        five();
    } else
        six();
```

# Continuation lines

When a statement wraps, indent the continuation four spaces past
the start of the expression (past "if (" or the "=").  Put the
operator (&&, ||, +, ?, :) at the *start* of the continuation line,
so it can't be mistaken for a new statement:

```
    if (xfp != NULL && xfp->xf_trie != NULL
            && xfp->xf_status == XO_STATUS_PRED) {
        ...
    }

    xo_trie_id_t *listp = parent
        ? &xtp->xt_nodes[parent].xtn_child
        : &xtp->xt_root;
```

- "for" statements that need continuation get "special" treatment,
  when possible: the continuation lines are given 8 extra spaces of
  indentation:

```
    for (some_long_type_t pointer = some_function(xxx); valid(pointer);
            pointer = next(pointer)) {
        nested_here();
        more_here();
    }
```

The goal is that the reader can "know" the continuation lines are part
of the "for" and not regular nested statements.  "pointer = ..." is
clearly not a normal nested statement.

# Switch statements

- "case" labels sit at the same indent as "switch"; the body is
  indented one more level.
- Each case ends with "break;" or "/* fall through */", followed by
  a blank line before the next case.
- Stacked case labels that share a body are fine.
- Don't wrap a case body in braces.  If the first statement is a
  declaration, put an empty statement after the colon:

```
    case FOO:;
        int foo = 5;
        this_works(foo);
        break;
```

Yes, it's subtle and easily missed; yes, this is really just a problem
in the C grammar.  But it's a simpler way to handle this.

# Naming

Prefixes are namespaces.  Every typedef, function, macro and struct
field carries one.  For the "libxo" library, "xo_" is a suitable
prefix; choose one that avoids namespace collisions.  In other projects,
use that project's prefix and its equivalents, and follow the
existing code where it differs.

- Types: "xo_noun_t" for the typedef, "xo_noun_s" for the struct
  tag (this allows opaque types).
- Functions: lower snake_case, "xo_verb_noun" or "xo_noun_verb" to
  match the family ("xo_buf_append", "xo_stack_cur").
  - Internal workers: "xo_do_verb_noun".
  - Public variants use suffixes: "_h" (takes a handle), "_hf"
    (handle plus flags), "_hv" (handle plus va_list), "_d" (DTRT).
    The plain and "_h" forms are one-line wrappers around the
    fullest form, with no logic of their own.
  - When many variants turn into a common internal function, use
    trailing suffixes to indicate something about the differing
    arguments.

- Struct fields take a short prefix from the struct name: "xo_" in
  xo_handle_s, "xb_" in xo_buffer_s, "xs_" in xo_stack_s, "xli_" in
  xo_locale_info_s, "xtn_" in xo_tnode_s.
- Flags: each flag word has its own type and prefix built from the
  struct prefix plus "F": "xo_xsf_flags_t" holds "XSF_*", xo_iflags
  holds "XOIF_*", xli_flags holds "XLIF_*".  States, ops, and other
  enumerations get their own prefix too (XSS_*, XO_OP_*, XO_STATUS_*).
  Comment each flag with what it means.
- A pointer to a prefixed type is named for the prefix plus "p":
  "xop" (handle), "xbp" (buffer), "xsp" (stack frame), "xlip"
  (locale info), "xfip" (field info).
- Other common locals: "rc" for return codes and byte counts, "cp"
  and "ep" for a char pointer and its end, "len" for a length.
  Output parameters end in "p" ("addedp").
- Array members: "foo" holds the entries, "foo_count" the number in
  use, "foo_max" the allocated size.  Not "nfoo", "foo_cap",
  "foo_size", "foo_len".
- No one-letter names except "i" and "j" as loop counters.
- Never name anything "end" (it was once a magic linker symbol); use
  "endp" or "ep".
- Macros and constants: upper snake case with the subsystem's prefix
  ("XO_BUFSIZ", "XO_MAX_ANCHOR_WIDTH").  Macro parameters start with
  "_": "XSS_TRANSITION(_old, _new)".
- Truth values are int with TRUE/FALSE; this code doesn't use bool.

# Function bodies

- Public entry points and anything that may get a NULL handle start
  by normalizing it: "xop = xo_default(xop);".
- Declare common locals at the top of the function.  Otherwise
  declare a variable where it first gets a meaningful value; don't
  declare it early with a dummy value.
- Functions that build output return "ssize_t rc", which starts at 0
  and is returned at the bottom.  Negative means error.
- Check a callee's rc and pass it up: "if (rc < 0) return rc;" (on
  two lines).  When a return value is ignored on purpose, write the
  "(void)" cast.
- "goto done" (or "bail") is fine for a single cleanup/exit point and
  for breaking out of nested loops.  Don't use it to jump backwards.
- Report a caller's mistake or a runtime failure with xo_failure(),
  starting the message with the function name when that helps
  ("xo_depth_check: out of memory (%d)").  Debug tracing uses xo_dbg()
  in the same form.
- Don't add checks for things that can't happen in correct use.
- Use alloca() for small, bounded temporary copies.
- For an index into a growable array, store the index or offset
  ("xo_off_t", a node id) rather than a pointer, since realloc moves
  the array.  Id 0 means "none" when ids are 1-based.
- Use "ssize_t" for sizes and counts that can signal an error with a
  negative value, "size_t" only when the value can never be negative.
  Fix a type instead of casting; casts should be rare.
- Pointer tests can be "if (cp)" or "if (cp == NULL)"; use whichever
  reads better at that spot.

# Macros

- Multi-statement macros use "do { ... } while (0)".
- Parenthesize every use of a macro argument:
  "(((_flag) & (_bit)) ? 1 : 0)".
- Mark unused parameters with "UNUSED" after the name:
  "xo_style (xo_handle_t *xop UNUSED)".
- Write wrapper macros for repeated idioms (XOF_ISSET, XOIF_SET, ...)
  instead of spelling out the bit operations each time.

# Conditional compilation

- Every "#else" and "#endif" carries a comment naming the macro its
  "#if" tested: "#endif /* LIBXO_NEED_FILTERS */".
- Prefer feature macros (LIBXO_NEED_FILTERS, HAVE_*) to platform
  macros.
- Keep #ifdefs out of the middle of functions.  Hide the difference
  in a small inline function or macro (see xo_style() and
  xo_text_only()) so the compiler drops the dead code and the logic
  stays readable.
- Code inside "#if" blocks is indented like the code around it; the
  "#" lines themselves start in column 1.

# Comments

- Use /* */ only; no "//".
- Put a block comment before every non-trivial function saying what
  it does and anything the caller needs to know.  Start with a verb:
  "Return ...", "Replace ...", "Callback to ...".  Public API
  functions may use "/**".
- Block comment form:

```
    /*
     * Explain why, not what.  Keep sentences tight.  Two spaces
     * after a period.
     */
```

- Short comments go on the same line as struct fields, #defines, and
  if conditions, or on their own line just above a short step
  ("/* Make a suitable padding field and emit it */").
- Comments explain the why: constraints, invariants, ordering
  requirements, what breaks if you change it.  Don't restate the
  code.  Keep them short enough that people will actually read them.
- A comment above a struct or flag set says what it's for and how
  the pieces relate.
- A light, plain-spoken tone is fine ("Rather lame that we can't
  count on these...").  Say what you mean.
- To start a new section of a file, write a normal block comment
  describing what's in it.  No separator lines, no boxes, no runs of
  dashes or "=", and no comments on close braces.
- No history: no "phase N", "PR 123", "moved from foo.c", "fixed
  bug where...", "previously...", "new:", or "TODO from review".  Put
  that in the commit message.

- Don't make "picture" comments, like:

   /* -----------------------------------------------------------------------
    * Coarse type category (kept as fallback for conversions not in the
    * precise path and for the XFF_ARGUMENT name-slot check).
    * ----------------------------------------------------------------------- */

or:

 /* ------------------------------------------------------------------ */
 /* Op type                                                             */
 /* ------------------------------------------------------------------ */

- In fact, don't make comments with sequences of dashes.  Use
  whitespace for separation, not "/* -------------- */"

# Files

Include files should have protection from multiple inclusion, using
the header filename and possibly the library name or library
prefix (or whatever is needed to avoid collision).  For example
<libxo/xo_proton.h> might have:

```
/*
 * <SPDX line>
 * Copyright <...>
 */
 
/**
 * <description>
 */

#ifndef XO_PROTON_H
#define XO_PROTON_H
/* contents */
#endif /* XO_PROTON_H */
```

- Each file starts with the SPDX/copyright block used in the tree,
  ending with the author and date ("Phil Shafer, July 2014"),
  followed by a block comment describing the file's purpose.
- Then #includes: system headers first, then "xo_config.h", then the
  project headers.
- Internal headers say they're internal.  Header code that may be
  compiled as C++ keeps the casts C++ needs (such as on
  xo_realloc() results), with a comment saying why.
