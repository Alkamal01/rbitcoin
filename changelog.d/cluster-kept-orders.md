Changed

- **Clusters keep their order between changes, as in Core.** A change
  relinearizes a cluster from the order it had, and each admit, block and
  reorg spends more work on clusters that are not yet optimal. A cluster too
  big to finish in one run, which only a raised `-limitclustercount` allows,
  now finishes over later changes instead of keeping its first order. Reads
  use the kept order instead of linearizing again, and the replacement
  diagram check judges against it (#927).
