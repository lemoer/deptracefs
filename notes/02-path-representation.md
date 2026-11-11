# Path/FileTree Representation

## For What?

For what do we need it?
- Store representation:
    - path -> inode
    - path -> not found
- Being able to handle move and renames
    - What does that mean?
- Print paths (later on maybe)

## Potential Requirements

- Hashable?
    - Maybe necessary to use it?

## Problems

- E.g. one view might move a file while another still has an open fd to a file.
    - Why is this a problem?
    - Not really a problem, since we keep the inode.
- A directory might be moved, so a file which was not found before becomes available.
    - A Read(Failed)->WriteByOtherView->Read can maybe not be detected sucessfully.
    - This Read will go though lookup() or listdir() again.
    - So here, we have the chance to detect it.
    - A lookup call always has an existing parent.
    - PotentialFutureInode

## What do we need?

- When a failed lookup happens:
    - Insert into a hashmap (parentInode, filename) -> 
- When a sucessful lookup happens:
    - Resolve (parentInode, filename) -> (lowerInode, dev)
    - Lookup (lowerInode, dev) in a Hashmap -> fuseInode
    - Mark the lookup (view, fuseInode)
- When a move happens:
    - 
- When a rename happens:
    -
- When an rm happens