Changed

- **An Electrum touch-set build no longer blocks lookups of other blocks.**
  `block_touch_in` held the shared touch-set cache lock while it read a new
  block from disk, so a subscription check on an already-cached height
  waited out any other height's build. The lock is now released for the
  build. Two callers that miss the same block may both build it; the first
  set stored is the one served. The build also reads its txs' parent edges
  with one `input_edges_span` per run of txs, not one prevout read per tx
  (#2889).
