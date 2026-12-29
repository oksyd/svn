## [0.1.20] - 2026-12-29

### 🚀 Features

- Expand commits and exports, add tree diffs and merge-aware blame
## [0.1.19] - 2026-12-28

### ⚙️ Miscellaneous Tasks

- Release svn version 0.1.19
## [0.1.18] - 2026-12-25

### 🐛 Bug Fixes

- Remove RFC 2045 linebreaks from base64 SASL responses
- Correct SASL negotiation

### ⚙️ Miscellaneous Tasks

- Release svn version 0.1.18
## [0.1.17] - 2026-11-13

### ⚙️ Miscellaneous Tasks

- Release svn version 0.1.17
## [0.1.16] - 2026-10-14

### 🐛 Bug Fixes

- Include required empty list in all-revprops log requests

### ⚙️ Miscellaneous Tasks

- Release svn version 0.1.16
## [0.1.15] - 2026-09-26

### 🐛 Bug Fixes

- Reject malformed SVN input without panicking

### ⚙️ Miscellaneous Tasks

- Release svn version 0.1.15
## [0.1.14] - 2026-09-23

### ⚙️ Miscellaneous Tasks

- Release svn version 0.1.14
## [0.1.13] - 2026-06-11

### 🐛 Bug Fixes

- *(commit)* Send repository URLs for copy sources

### ⚙️ Miscellaneous Tasks

- Release svn version 0.1.13
## [0.1.12] - 2026-06-11

### 🧪 Testing

- *(interop)* Prevent svnserve test stack overflow

### ⚙️ Miscellaneous Tasks

- Release svn version 0.1.12
## [0.1.11] - 2026-06-11

### 🚀 Features

- *(commit)* Add high-level builder operations

### ⚙️ Miscellaneous Tasks

- Release svn version 0.1.11
## [0.1.10] - 2026-04-30

### ⚙️ Miscellaneous Tasks

- Release svn version 0.1.10
## [0.1.9] - 2026-04-30

### 🐛 Bug Fixes

- Harden svn protocol and filesystem edge cases
- Harden SVN protocol parsing and export safety

### ⚙️ Miscellaneous Tasks

- Update justfile
- Release svn version 0.1.9
## [0.1.8] - 2026-04-22

### ⚙️ Miscellaneous Tasks

- Release svn version 0.1.8
## [0.1.7] - 2026-03-31

### 🚜 Refactor

- Finish src modularization and shared editor cleanup

### ⚙️ Miscellaneous Tasks

- *(ci)* Update ci.yaml
- Add examples
- Add benches
- Release svn version 0.1.6
- Add examples
- *(ci)* Update ci.yaml
- Release svn version 0.1.7
## [0.1.5] - 2026-01-06

### 🚀 Features

- Add svn+ssh:// support

### 🐛 Bug Fixes

- Remove doc_auto_cfg for docs.rs
- Reconnect and retry ra_svn ops on unexpected EOF

### ⚙️ Miscellaneous Tasks

- Release svn version 0.1.4
- Release svn version 0.1.5
## [0.1.3] - 2025-12-29

### 🚀 Features

- Add IPv6 URLs and harden builders/CI
- Add SessionPool for concurrent sessions
- Add CommitBuilder with svndiff1/2 textdeltas
- Add apply_textdelta for svndiff0/1/2
- Add svndiff0/1/2 textdelta decoder
- Materialize get-file-revs contents via svndiff
- Add fs export, streaming commit, and diff/blame helpers
- Add async editor handler APIs
- Add async filesystem export via TokioFsEditor
- Support copy_from in filesystem export editors
- Configurable session pools

### 🐛 Bug Fixes

- Apply dir copy_from early for correct delta bases
- Harden filesystem export against symlink traversal
- Harden export against reparse point traversal
- Harden export delete and normalize relpaths
- Validate server paths and surface editor errors
- Avoid zero-length svndiff instructions

### ⚡ Performance

- *(ra_svn)* Batch writes and reduce allocations

### ⚙️ Miscellaneous Tasks

- Release svn version 0.1.3
## [0.1.2] - 2025-12-28

### ⚙️ Miscellaneous Tasks

- Add CHANGELOG.md
- *(ci)* Update
- Add LICENSE
- *(docs)* Update README.md
- Release svn version 0.1.2
## [0.1.1] - 2025-12-28

### 🐛 Bug Fixes

- *(auth)* Retry next mechanism after SASL failure
- *(lock)* Normalize LockDesc.path
- *(rasvn)* Encode editor rev as optional tuple

### 🧪 Testing

- *(interop)* Start svnserve with -d
- *(interop)* Use valid property-only commit

### ⚙️ Miscellaneous Tasks

- Init commit
- Update Cargo.toml
- Release svn version 0.1.1
