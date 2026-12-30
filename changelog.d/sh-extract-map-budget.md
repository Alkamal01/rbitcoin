Fixed

- **The scripthash index build holds postings in fixed-size buffers.** Each
  worker kept them in hash maps that used more memory than they were counted
  for, and a 16 GiB host ran out while collecting them. A worker's buffers now
  take at most 1 GiB of the 1.5 GiB it is counted for (#3044).
