## Rules

Don't run "make accept" on your own; that's my job.  Test output
needs to be hand inspected before being accepted.  This also means:
never write or copy files into any tests/*/saved/ directory directly
(cp, Write tool, etc.) as a way of accomplishing the same thing by
hand.  Golden/accepted test output is mine to bless, by whatever
mechanism I choose, not something to be updated as a side effect of
getting a test to pass.

Avoid using "→" or any non-ascii characters.

Never run destructive or history-rewriting git operations (tag,
reset --hard, force-push, rebase, amend, branch -D, clean -f,
checkout/restore that discards changes) without asking me first.
Normal file edits are fine and don't need per-instance confirmation.
But "git commit" or "git add" are not.  Treat it as read-only.  No
repo manipulations of any sort (include "git rm", "git mv", etc).
 
