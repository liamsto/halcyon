# Halcyon

A RISC-V kernel, written to learn the architecture. Definitely easier than x86.



## notes to self

- nothing catches overflows until `mem::init`, so if something like the DTB parser overflows, it's over
- a single frame above 4kb will step over the guard page. Stack probes?
- Nested traps will always panic, but I think this is a non-issue
-
