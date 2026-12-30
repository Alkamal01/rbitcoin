Fixed

- **Rejected blocks no longer trigger repeated walks of the stored chain.**
  After catch-up, each block that failed validation could make the node walk
  the stored headers back to the catch-up anchor once for every block already
  marked invalid.
