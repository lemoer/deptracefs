# Archtecture

## Split Architecture

```
    |---------------|
    | Analysis Part | High-Level Analysis (action_processor.rs)
    |_______________|
        ^
Actions |      (passes an instance of Action and UserId)
        |
    |------------|
    | Lower Part | IO Passthrough Handling (fs.rs, passthrough_file.rs, ...)
    |____________|
       ^|    |^
  Fuse ||    || 
       |v    v|
    |--------------|
    | Linux Kernel |
    |______________|

```

## Key Assumptions

- A1: Lower fs is not modified externally during run (only through this fs)!

## Decisions

- D1: The same directory can be mounted in multiple locations (called views).

## Common Data Model

- LowerInodeId:
    - Pair (devId, inodeID)

## Lower Data Model

- FileData:
    - One instance per LowerInodeId
    - Holds a path fd to a lower directory or file.
- PassthroughFile:
    - Is a handler
    - The struct:
        - Holds a reference to FileData object
        - Holds the ino for the fuse
        - Holds a reference to the view
        - Holds some other static foo
    - Struct is created once and never modified.
- View:

