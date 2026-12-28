# Release Candidate Evidence

Committed evidence for release candidate checklists, one directory per run
date: `docs/releases/evidence/<YYYY-MM-DD>/`.

A release candidate checklist may cite only two kinds of evidence:

1. A full CI run URL plus the name of the uploaded artifact.
2. A repository-relative path under this directory, with the files committed.

Scratch paths such as `/tmp/...` or `$RUNNER_TEMP/...` are not evidence. They
are cleared, so nobody can check the claim afterwards.

When a gate is run locally, copy the summary file, the relevant logs, and the
screenshots you intend to cite into a dated directory here and commit them.
Keep it small: cite the specific files that support the claim, not every byte
the smoke produced.

Screenshots are normally ignored by the repository `.gitignore`. PNG files
under this directory are exempt so evidence captures can be committed.

## November 2026 captures

The logs, screenshots, receipts and checksums of the 2026-11-12, 2026-11-17
and 2026-11-18 runs, and of the 2026-11-13 runs under `docs/research/`, are no
longer in the tree. The reports remain and link to them at commit
[`4016bed5`](https://github.com/Trav55555/ultty/tree/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence),
the last to hold them; `git show 4016bed5:<path>` prints one, also for a path a
report names without a link.
