We maintain 2 separate branches:

1. `kotlin` is the 'main' branch for our fork, which we contribute to continually. Here, we integrate upstream wit-bindgen changes via *merge commits*, in order to ensure downstream clones of this repository are not broken, as would be the case with rebasing the fork's changes on top of upstream + force-pushing.
2. `kotlin-rebased` does exactly what is described at the end of 1.: rebase the changes on top of upstream. This is in the hope that in the future, this branch can easily be turned into an upstream PR.

In order to maintain these 2 branches, during a merge from upstream, we broadly follow this procedure:
1. As `kotlin` is the branch that is being contributed to regularly, `kotlin-rebased` is naturally behind, so cherry-pick all the new `kotlin` commits to `kotlin-rebased`
2. Rebase `kotlin-rebased` to the latest upstream, solving conflicts etc.
    
    NOTE: In the likely case that some manual migration effort is necessary after conflict resolution to keep the kotlin generator compiling and passing tests, *postpone committing this until after step 3/4*. See step 5 for why. In practice, this might make the process a bit non-linear: it's probably best to write the migration logic once just after rebasing `kotlin-rebased` to the latest upstream, so that you reach and verify the desired worktree state once. Then, stash or otherwise save those changes, and proceed with the process as described here.
3. Create a *'fake merge commit'* for the `kotlin` branch (*very roughly, don't just copy-paste this blindly!*)
    
    `git commit-tree kotlin-rebased^{tree} -p kotlin -p upstream-branch -m $mergeCommitMessage`
4. Make the fake merge commit the new HEAD of `kotlin`
5. It's probably necessary to manually migrate some things to keep the kotlin generator compiling and passing the tests; add this as a separate commit afterwards. For `kotlin-rebased`, this simply means as the newest commit, but for `kotlin`, it means the commit ***after*** the fake merge-commit that was just created in step 3.

Sanity checks:
- In the end, the actual worktree between `kotlin` and `kotlin-rebased` should be the exact same. They just represent different histories to get to the same point.
- `kotlin-rebased` should contain no merge commits (at least none created by us).
- The tests should pass, see the README (NOTE: at the time of writing the tests aren't described in the README yet, unfortunately).
