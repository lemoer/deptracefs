# Unique Resource Ordering

- Goal is to have a state which resources have been written already.
- Threfore we must have a unique description of resources.

## Events

- Failed lookups are characterized by:
    - (parent_inode, filename)
- Successful lookups are characterized by:
    - (parent_inode, filename) or (inode)
- Directory listings:
    - (directory_inode)
- File Read:
    - (inode)
- File Write:
    - (inode)

## Potential Problems

- Failed lookups are not represented by an inode.
    - The same "resource" might later be represented by an inode.
    - => Non-unique representation  

## Approaches

a. Assign an inode to a failed lookup
    - Inode will be used in future, if a file is created there.
    - However, this would be inconsistet, if another file is moved/renamed there later on instead.
b. Accept non-uniqueness
    - We only need uniqueness to detect write after read or write after write.

---

---

---


## Later implications

- Do we want to do hashing of conents later on?

### Dissecting Tool Goals

a. Understand data paths
    - Which data is written/read by which process?
b. Understand reproducibility
    - Which processes produce reproducible output and which do not? 

### What Data is Needed?

a. Understand data paths
    - Who reads which data when.
b. Understand reproducibility
    - State of resources before they are used/modified.
    - State of resources after the process has ended.

### Questions

- Do we have to find out later that a new file exists in a directory?
    - Answer: Yes, maybe. But we can implement that later.
