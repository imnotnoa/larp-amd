# Notes for Claude (imnotnoa/larp-amd fork)

## Always include pull request 720

Every build made from this fork must contain iceboerg00/larp-amd pull request 720
("fix(shader): skip unwritten samples in water reflections", commit `d13781e`), unless
upstream has merged it already. Check with:

    git merge-base --is-ancestor d13781e HEAD && echo present

If it is missing, fetch `pull/720/head` from https://github.com/iceboerg00/larp-amd and
merge it before building. This is the owner's standing request.

## Build branches

- `amd-4.6.1-met-prs`: larp-amd 4.6.1 with pull requests 720, 716, 711-714, 611, 417, 749 and
  the explosion fix (pull request 209). Pull request 622 is part of 4.6.1 itself.
- `amd-4.6-met-prs`: the same set on 4.6.

Build: `cargo build --release -p larp`, with `LARP_RELEASE_VERSION` set to the branch name so
F9 shows which build runs. The first start translates the shaders again.
