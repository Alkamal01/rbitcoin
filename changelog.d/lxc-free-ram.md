Fixed

- **A node in an LXC container counts RAM used outside the container.** With no
  memory limit set, `MemAvailable` there is the machine's RAM less what the
  container uses. The scripthash index and `tx.head` builds started workers for
  RAM that other programs held, and the node could be killed for it. They now
  also work out the figure for the whole machine, from `/proc/vmstat` and
  `/proc/zoneinfo` (#3044).
