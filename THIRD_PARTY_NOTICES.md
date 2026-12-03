# Third-Party Open Source Notices

Fovea itself is licensed under the MIT License (see `LICENSE` in the repository root).
When distributing Fovea in source or compiled binary form (such as standalone Windows
`fovea.exe` archives or installers), include both `LICENSE` and this
`THIRD_PARTY_NOTICES.md` file alongside the distribution to satisfy the attribution,
copyright-notice, and license-text requirements of the Apache License 2.0 (Section 4),
the MIT License, the zlib License, the BSD 3-Clause License, the Unicode License v3,
the W3C Software and Document Notice and License, and other permissive open-source
licenses.

Fovea contains **no** GPL, LGPL, or AGPL dependencies or source code.

This inventory covers every third-party dependency resolved by
`cargo tree -p fovea -e normal --format "{p} | {l}"` for the Windows MSVC release binary
(64 runtime-linked crate entries + bundled SQLite `3.54.1` + 10 compile-time procedural
macro / macro-support crate entries), verified directly against upstream crate manifests,
`LICENSE*` / `NOTICE` / `COPYRIGHT` files, and source headers locked in `Cargo.lock`.

---

## 1. CPUI (`cpui`, `cpui-render`, `cpui-icons` v0.1.3)

- **Repository**: <https://github.com/DEEIX-AI/cpui>
- **License**: Apache License, Version 2.0 (`Apache-2.0`)
- **Copyright**: Copyright 2026 Chenyme and DEEIX AI

### Upstream `NOTICE` (Verbatim)

The following attribution notice is reproduced verbatim from the upstream `NOTICE` file
bundled with `cpui`, `cpui-render`, and `cpui-icons` v0.1.3 in compliance with Section 4(d)
of the Apache License, Version 2.0:

```text
CPUI
Copyright 2026 Chenyme (https://github.com/chenyme) and DEEIX AI (https://deeix.com)

This product is licensed under the Apache License, Version 2.0.
See the LICENSE file for the full license text.

The rendering layer (crates/cpui-render) is derived from
Winc (https://github.com/DEEIX-AI/Winc), Copyright 2026 Chenyme and DEEIX AI,
licensed under the Apache License, Version 2.0.

The license does not grant permission to use the CPUI name or logo; see
https://github.com/DEEIX-AI/cpui/blob/main/TRADEMARKS.md.
```

---

## 2. `rusqlite`, `libsqlite3-sys`, and Bundled SQLite (`3.54.1`)

- **`rusqlite` v0.43.0 & `libsqlite3-sys` v0.40.0**
  - **Repository**: <https://github.com/rusqlite/rusqlite>
  - **License**: MIT (`MIT`)
  - **Copyright (verbatim from upstream `LICENSE`)**: `Copyright (c) 2014 The rusqlite developers`
- **SQLite `3.54.1` (statically compiled & linked via `libsqlite3-sys` `bundled` feature)**
  - **Homepage / Copyright Notice**: <https://www.sqlite.org/copyright.html>
  - **License**: Public Domain (see verbatim dedication in Section 5.7)

---

## 3. Complete Third-Party Dependency Inventory (`cargo tree -p fovea -e normal`)

### 3.1 Runtime-Linked Third-Party Crates (64 Crate Entries + Bundled SQLite)

| Crate | Version | SPDX License | Upstream Copyright / Attribution | Repository |
| --- | --- | --- | --- | --- |
| `accesskit` | `0.25.2` | `MIT OR Apache-2.0` | Copyright 2021-2023 The AccessKit Authors; derived in part from Chromium (`Copyright 2018 The Chromium Authors`, BSD-3-Clause) and `kurbo` (`Copyright 2018 The kurbo Authors`, Apache-2.0 OR MIT) | <https://github.com/AccessKit/accesskit> |
| `accesskit_consumer` | `0.39.2` | `MIT OR Apache-2.0` | Copyright 2021-2023 The AccessKit Authors; derived in part from Chromium (`Copyright 2018, 2021 The Chromium Authors`, BSD-3-Clause) | <https://github.com/AccessKit/accesskit> |
| `accesskit_windows` | `0.35.2` | `MIT OR Apache-2.0` | Copyright 2021-2024 The AccessKit Authors; derived in part from Chromium (`Copyright 2021 The Chromium Authors`, BSD-3-Clause) | <https://github.com/AccessKit/accesskit> |
| `accesskit_winit` | `0.34.2` | `Apache-2.0` | Copyright 2022, 2025-2026 The AccessKit Authors | <https://github.com/AccessKit/accesskit> |
| `bitflags` | `2.13.2` | `MIT OR Apache-2.0` | Copyright (c) 2014 The Rust Project Developers | <https://github.com/bitflags/bitflags> |
| `bytemuck` | `1.25.2` | `Zlib OR Apache-2.0 OR MIT` | Copyright (c) 2019 Daniel "Lokathor" Gee. | <https://github.com/Lokathor/bytemuck> |
| `cfg-if` | `1.0.5` | `MIT OR Apache-2.0` | Copyright (c) 2014 Alex Crichton | <https://github.com/rust-lang/cfg-if> |
| `chrono` | `0.4.45` | `MIT OR Apache-2.0` | Copyright (c) 2014--2026, Kang Seonghoon and contributors. | <https://github.com/chronotope/chrono> |
| `cpui` | `0.1.3` | `Apache-2.0` | Copyright 2026 Chenyme and DEEIX AI (see Section 1 `NOTICE`) | <https://github.com/DEEIX-AI/cpui> |
| `cpui-icons` | `0.1.3` | `Apache-2.0` | Copyright 2026 Chenyme and DEEIX AI (see Section 1 `NOTICE`) | <https://github.com/DEEIX-AI/cpui> |
| `cpui-render` | `0.1.3` | `Apache-2.0` | Copyright 2026 Chenyme and DEEIX AI (derived from `Winc`; see Section 1 `NOTICE`) | <https://github.com/DEEIX-AI/cpui> |
| `cursor-icon` | `1.2.0` | `MIT OR Apache-2.0 OR Zlib` | Copyright (c) 2023 Kirill Chibisov; `src/lib.rs` includes portions of W3C CSS Basic User Interface Module Level 3 (`#cursor`, `Copyright © 2018 W3C® (MIT, ERCIM, Keio, Beihang)`; `Copyright © 2023 World Wide Web Consortium`, W3C Software and Document Notice and License; see Sections 4.5 & 5.8) | <https://github.com/rust-windowing/cursor-icon> |
| `dpi` | `0.1.2` | `Apache-2.0 AND MIT` | The winit contributors (`Apache-2.0`); includes `rust-lang/libm` math code (`MIT`: Copyright (c) 2018 Jorge Aparicio and upstream `musl libc` / CORE-MATH notices; see Section 4.1) | <https://github.com/rust-windowing/winit> |
| `fallible-iterator` | `0.3.0` | `MIT/Apache-2.0` | Copyright (c) 2015 The rust-openssl-verify Developers | <https://github.com/sfackler/rust-fallible-iterator> |
| `fallible-streaming-iterator` | `0.1.9` | `MIT/Apache-2.0` | Copyright (c) 2016 The fallible-streaming-iterator Developers | <https://github.com/sfackler/fallible-streaming-iterator> |
| `foldhash` | `0.2.0` | `Zlib` | Copyright (c) 2024 Orson Peters | <https://github.com/orlp/foldhash> |
| `font-types` | `0.12.7` | `MIT OR Apache-2.0` | Copyright (c) 2019 Fontations Developers | <https://github.com/googlefonts/fontations> |
| `getrandom` | `0.4.3` | `MIT OR Apache-2.0` | Copyright (c) 2018-2026 The rust-random Project Developers; Copyright (c) 2014 The Rust Project Developers | <https://github.com/rust-random/getrandom> |
| `hashbrown` | `0.17.2` | `MIT OR Apache-2.0` | Copyright (c) 2016 Amanieu d'Antras | <https://github.com/rust-lang/hashbrown> |
| `hashlink` | `0.12.2` | `MIT OR Apache-2.0` | The hashlink contributors; derived in part from `linked-hash-map`, Copyright (c) 2015 The Rust Project Developers | <https://github.com/djc/hashlink> |
| `itoa` | `1.0.19` | `MIT OR Apache-2.0` | David Tolnay | <https://github.com/dtolnay/itoa> |
| `libsqlite3-sys` | `0.40.0` | `MIT` | Copyright (c) 2014 The rusqlite developers (bundles SQLite `3.54.1` in Public Domain) | <https://github.com/rusqlite/rusqlite> |
| `memchr` | `2.8.3` | `Unlicense OR MIT` | Copyright (c) 2015 Andrew Gallant | <https://github.com/BurntSushi/memchr> |
| `memmap2` | `0.9.12` | `MIT OR Apache-2.0` | Copyright (c) 2020 Yevhenii Reizner; Copyright (c) 2015 Dan Burkert | <https://github.com/RazrFalcon/memmap2-rs> |
| `num-traits` | `0.2.19` | `MIT OR Apache-2.0` | Copyright (c) 2014 The Rust Project Developers | <https://github.com/rust-num/num-traits> |
| `once_cell` | `1.21.4` | `MIT OR Apache-2.0` | Aleksey Kladov | <https://github.com/matklad/once_cell> |
| `pin-project-lite` | `0.2.19` | `Apache-2.0 OR MIT` | Taiki Endo and `pin-project-lite` contributors | <https://github.com/taiki-e/pin-project-lite> |
| `raw-window-handle` | `0.6.2` | `MIT OR Apache-2.0 OR Zlib` | Copyright (c) 2019 Osspial (`MIT`); Copyright (c) 2020 Osspial (`Zlib`) | <https://github.com/rust-windowing/raw-window-handle> |
| `read-fonts` | `0.41.0` | `MIT OR Apache-2.0` | Copyright (c) 2019 Fontations Developers | <https://github.com/googlefonts/fontations> |
| `rusqlite` | `0.43.0` | `MIT` | Copyright (c) 2014 The rusqlite developers | <https://github.com/rusqlite/rusqlite> |
| `serde` | `1.0.229` | `MIT OR Apache-2.0` | Erick Tryzelaar, David Tolnay, and serde contributors | <https://github.com/serde-rs/serde> |
| `serde_core` | `1.0.229` | `MIT OR Apache-2.0` | Erick Tryzelaar, David Tolnay, and serde contributors | <https://github.com/serde-rs/serde> |
| `serde_json` | `1.0.154` | `MIT OR Apache-2.0` | Erick Tryzelaar, David Tolnay, and `serde_json` contributors | <https://github.com/serde-rs/json> |
| `skrifa` | `0.44.0` | `MIT OR Apache-2.0` | Copyright (c) 2019 Fontations Developers | <https://github.com/googlefonts/fontations> |
| `smallvec` | `1.16.6` | `MIT OR Apache-2.0` | Copyright (c) 2018 The Servo Project Developers | <https://github.com/smallvec/smallvec> |
| `smol_str` | `0.2.2` | `MIT OR Apache-2.0` | Aleksey Kladov and `rust-analyzer` contributors | <https://github.com/rust-analyzer/smol_str> |
| `softbuffer` | `0.4.8` | `MIT OR Apache-2.0` | Copyright 2022 Kirill Chibisov | <https://github.com/rust-windowing/softbuffer> |
| `static_assertions` | `1.1.0` | `MIT OR Apache-2.0` | Copyright (c) 2017 Nikolai Vazquez | <https://github.com/nvzqz/static-assertions-rs> |
| `swash` | `0.2.10` | `Apache-2.0 OR MIT` | Copyright (c) 2020 Chad Brokaw | <https://github.com/dfrg/swash> |
| `sys-locale` | `0.3.2` | `MIT OR Apache-2.0` | Copyright (c) 2021 1Password | <https://github.com/1Password/sys-locale> |
| `thiserror` | `2.0.21` | `MIT OR Apache-2.0` | David Tolnay | <https://github.com/dtolnay/thiserror> |
| `tracing` | `0.1.44` | `MIT` | Copyright (c) 2019 Tokio Contributors | <https://github.com/tokio-rs/tracing> |
| `tracing-core` | `0.1.36` | `MIT` | Copyright (c) 2019 Tokio Contributors | <https://github.com/tokio-rs/tracing> |
| `unicode-bidi` | `0.3.18` | `MIT OR Apache-2.0` | Copyright 2015, 2017 The Servo Project Developers; Copyright (c) 2015 The Rust Project Developers; Copyright 2023 The Mozilla Foundation | <https://github.com/servo/unicode-bidi> |
| `unicode-segmentation` | `1.13.3` | `MIT OR Apache-2.0` | Copyright (c) 2015 The Rust Project Developers (`kwantam`, `Manish Goregaokar`) | <https://github.com/unicode-rs/unicode-segmentation> |
| `uuid` | `1.29.3` | `Apache-2.0 OR MIT` | Copyright (c) 2014 The Rust Project Developers; Copyright (c) 2018 Ashley Mannix, Christopher Armstrong, Dylan DPC, Hunar Roop Kahlon | <https://github.com/uuid-rs/uuid> |
| `windows` | `0.62.2` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |
| `windows_x86_64_msvc` | `0.52.6` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |
| `windows-collections` | `0.3.2` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |
| `windows-core` | `0.62.2` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |
| `windows-future` | `0.3.2` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |
| `windows-link` | `0.2.1` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |
| `windows-numerics` | `0.3.1` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |
| `windows-result` | `0.4.1` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |
| `windows-strings` | `0.5.1` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |
| `windows-sys` | `0.52.0` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |
| `windows-sys` | `0.59.0` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |
| `windows-sys` | `0.61.2` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |
| `windows-targets` | `0.52.6` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |
| `windows-threading` | `0.2.1` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |
| `winit` | `0.30.13` | `Apache-2.0` | The winit contributors (including Pierre Krieger); `src/keyboard.rs` includes portions of W3C UI Events KeyboardEvent key & code Values (`Copyright © 2017 W3C® (MIT, ERCIM, Keio, Beihang)`; `Copyright © 2021 World Wide Web Consortium`, W3C Software and Document Notice and License; see Sections 4.4 & 5.8) | <https://github.com/rust-windowing/winit> |
| `yazi` | `0.2.2` | `Apache-2.0 OR MIT` | Copyright (c) 2020 Chad Brokaw | <https://github.com/dfrg/yazi> |
| `zeno` | `0.3.3` | `Apache-2.0 OR MIT` | Copyright (c) 2020 Chad Brokaw | <https://github.com/dfrg/zeno> |
| `zmij` | `1.0.23` | `MIT` | David Tolnay (Rust port of Victor Zverovich's C++ Żmij implementation) | <https://github.com/dtolnay/zmij> |
| `SQLite` (bundled via `libsqlite3-sys`) | `3.54.1` | Public Domain | Author disclaims copyright (see Section 5.7) | <https://www.sqlite.org/copyright.html> |

### 3.2 Compile-Time Procedural Macro & Macro-Support Crates (10 Crate Entries)

These crates appear in `cargo tree -p fovea -e normal` solely to expand Rust procedural macros at
compile time and are not linked as runtime libraries into `fovea.exe`; their copyright and
license notices are included below for completeness:

| Crate | Version | SPDX License | Upstream Copyright / Attribution | Repository |
| --- | --- | --- | --- | --- |
| `bytemuck_derive` | `1.12.1` | `Zlib OR Apache-2.0 OR MIT` | Copyright (c) 2019 Daniel "Lokathor" Gee. | <https://github.com/Lokathor/bytemuck> |
| `proc-macro2` | `1.0.107` | `MIT OR Apache-2.0` | David Tolnay, Alex Crichton | <https://github.com/dtolnay/proc-macro2> |
| `quote` | `1.0.47` | `MIT OR Apache-2.0` | David Tolnay | <https://github.com/dtolnay/quote> |
| `serde_derive` | `1.0.229` | `MIT OR Apache-2.0` | Erick Tryzelaar, David Tolnay, and serde contributors | <https://github.com/serde-rs/serde> |
| `syn` | `2.0.119` | `MIT OR Apache-2.0` | David Tolnay | <https://github.com/dtolnay/syn> |
| `syn` | `3.0.10` | `MIT OR Apache-2.0` | David Tolnay | <https://github.com/dtolnay/syn> |
| `thiserror-impl` | `2.0.21` | `MIT OR Apache-2.0` | David Tolnay | <https://github.com/dtolnay/thiserror> |
| `unicode-ident` | `1.0.27` | `(MIT OR Apache-2.0) AND Unicode-3.0` | David Tolnay; Copyright © 1991-2023 Unicode, Inc. (`Unicode-3.0`) | <https://github.com/dtolnay/unicode-ident> |
| `windows-implement` | `0.60.2` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |
| `windows-interface` | `0.59.3` | `MIT OR Apache-2.0` | Copyright (c) Microsoft Corporation. | <https://github.com/microsoft/windows-rs> |

---

## 4. Additional Upstream Attribution & Derivative Notices

### 4.1 `dpi` v0.1.2 (`LICENSE-LIBM-MIT`, Verbatim)

```text
This Rust library contains the following copyrights:

    Copyright (c) 2018 Jorge Aparicio

Portions of this software are derived from third-party works licensed under
terms compatible with the above MIT license:

* musl libc https://www.musl-libc.org/. This library contains the following
  copyright:

      Copyright © 2005-2020 Rich Felker, et al.

* The CORE-MATH project https://core-math.gitlabpages.inria.fr/. CORE-MATH
  routines are available under the MIT license on a per-file basis.

The musl libc COPYRIGHT file also includes the following notice relevant to
math portions of the library:

------------------------------------------------------------------------------
Much of the math library code (src/math/* and src/complex/*) is
Copyright © 1993,2004 Sun Microsystems or
Copyright © 2003-2011 David Schultz or
Copyright © 2003-2009 Steven G. Kargl or
Copyright © 2003-2009 Bruce D. Evans or
Copyright © 2008 Stephen L. Moshier or
Copyright © 2017-2018 Arm Limited
and labelled as such in comments in the individual source files. All
have been licensed under extremely permissive terms.
------------------------------------------------------------------------------
```

### 4.2 `accesskit` / `accesskit_consumer` / `accesskit_windows` Derivative Notices

- Portions of `accesskit` v0.25.2, `accesskit_consumer` v0.39.2, and `accesskit_windows` v0.35.2
  are derived from Chromium's accessibility abstraction:
  `Copyright 2018 The Chromium Authors. All rights reserved.` and
  `Copyright 2021 The Chromium Authors. All rights reserved.`
  (governed by the BSD 3-Clause License in Section 5.5).
- Portions of `accesskit` v0.25.2 (`src/geometry.rs`) are derived from `kurbo`:
  `Copyright 2018 The kurbo Authors.` (licensed under `Apache-2.0 OR MIT`).

### 4.3 `hashlink` v0.12.2 Derivative Notice

`This work is derived in part from the linked-hash-map crate, Copyright (c) 2015 The Rust Project Developers`
(licensed under `MIT OR Apache-2.0`).

### 4.4 `winit` v0.30.13 (`src/keyboard.rs`, W3C UI Events KeyboardEvent Specification Notices, Verbatim)

Reproduced verbatim from the header of `winit` v0.30.13 `src/keyboard.rs` (governed by the W3C
Software and Document Notice and License reproduced in full in Section 5.8):

```text
This file contains a substantial portion of the UI Events Specification by the W3C. In
particular, the variant names within `Key` and `KeyCode` and their documentation are modified
versions of contents of the aforementioned specification.

The original documents are:

### For `Key`
UI Events KeyboardEvent key Values
https://www.w3.org/TR/2017/CR-uievents-key-20170601/
Copyright © 2017 W3C® (MIT, ERCIM, Keio, Beihang).

### For `KeyCode`
UI Events KeyboardEvent code Values
https://www.w3.org/TR/2017/CR-uievents-code-20170601/
Copyright © 2017 W3C® (MIT, ERCIM, Keio, Beihang).

These documents were used under the terms of the following license. This W3C license as well as
the W3C short notice apply to the `Key` and `KeyCode` enums and their variants and the
documentation attached to their variants.
```

```text
--------- BEGINNING OF W3C SHORT NOTICE ---------------------------------------------------------

winit: https://github.com/rust-windowing/winit

Copyright © 2021 World Wide Web Consortium, (Massachusetts Institute of Technology, European
Research Consortium for Informatics and Mathematics, Keio University, Beihang). All Rights
Reserved. This work is distributed under the W3C® Software License [1] in the hope that it will
be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or
FITNESS FOR A PARTICULAR PURPOSE.

[1] http://www.w3.org/Consortium/Legal/copyright-software

--------- END OF W3C SHORT NOTICE ---------------------------------------------------------------
```

### 4.5 `cursor-icon` v1.2.0 (`src/lib.rs`, W3C CSS Basic User Interface Module Level 3 Notice, Verbatim)

Reproduced verbatim from the header of `cursor-icon` v1.2.0 `src/lib.rs` (governed by the W3C
Software and Document Notice and License reproduced in full in Section 5.8):

```text
This file contains a portion of the CSS Basic User Interface Module Level 3
specification. In particular, the names for the cursor from the #cursor
section and documentation for some of the variants were taken.

The original document is https://www.w3.org/TR/css-ui-3/#cursor.
Copyright © 2018 W3C® (MIT, ERCIM, Keio, Beihang)

These documents were used under the terms of the following license. This W3C
license as well as the W3C short notice apply to the `CursorIcon` enum's
variants and documentation attached to them.
```

```text
--------- BEGINNING OF W3C SHORT NOTICE
---------------------------------------------------------

winit: https://github.com/rust-windowing/cursor-icon

Copyright © 2023 World Wide Web Consortium, (Massachusetts Institute of
Technology, European Research Consortium for Informatics and Mathematics,
Keio University, Beihang). All Rights Reserved. This work is distributed
under the W3C® Software License [1] in the hope that it will be useful, but
WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or
FITNESS FOR A PARTICULAR PURPOSE.

[1] http://www.w3.org/Consortium/Legal/copyright-software

--------- END OF W3C SHORT NOTICE
--------------------------------------------------------------
```

---

## 5. Full License Texts

### 5.1 Apache License, Version 2.0 (`Apache-2.0`)

Applies to `cpui`, `cpui-render`, `cpui-icons`, `winit`, `accesskit_winit`, `dpi`, and all
dual-licensed crates offering `Apache-2.0` listed in Section 3:

```text
                                 Apache License
                           Version 2.0, January 2004
                        http://www.apache.org/licenses/

   TERMS AND CONDITIONS FOR USE, REPRODUCTION, AND DISTRIBUTION

   1. Definitions.

      "License" shall mean the terms and conditions for use, reproduction,
      and distribution as defined by Sections 1 through 9 of this document.

      "Licensor" shall mean the copyright owner or entity authorized by
      the copyright owner that is granting the License.

      "Legal Entity" shall mean the union of the acting entity and all
      other entities that control, are controlled by, or are under common
      control with that entity. For the purposes of this definition,
      "control" means (i) the power, direct or indirect, to cause the
      direction or management of such entity, whether by contract or
      otherwise, or (ii) ownership of fifty percent (50%) or more of the
      outstanding shares, or (iii) beneficial ownership of such entity.

      "You" (or "Your") shall mean an individual or Legal Entity
      exercising permissions granted by this License.

      "Source" form shall mean the preferred form for making modifications,
      including but not limited to software source code, documentation
      source, and configuration files.

      "Object" form shall mean any form resulting from mechanical
      transformation or translation of a Source form, including but
      not limited to compiled object code, generated documentation,
      and conversions to other media types.

      "Work" shall mean the work of authorship, whether in Source or
      Object form, made available under the License, as indicated by a
      copyright notice that is included in or attached to the work
      (an example is provided in the Appendix below).

      "Derivative Works" shall mean any work, whether in Source or Object
      form, that is based on (or derived from) the Work and for which the
      editorial revisions, annotations, elaborations, or other modifications
      represent, as a whole, an original work of authorship. For the purposes
      of this License, Derivative Works shall not include works that remain
      separable from, or merely link (or bind by name) to the interfaces of,
      the Work and Derivative Works thereof.

      "Contribution" shall mean any work of authorship, including
      the original version of the Work and any modifications or additions
      to that Work or Derivative Works thereof, that is intentionally
      submitted to Licensor for inclusion in the Work by the copyright owner
      or by an individual or Legal Entity authorized to submit on behalf of
      the copyright owner. For the purposes of this definition, "submitted"
      means any form of electronic, verbal, or written communication sent
      to the Licensor or its representatives, including but not limited to
      communication on electronic mailing lists, source code control systems,
      and issue tracking systems that are managed by, or on behalf of, the
      Licensor for the purpose of discussing and improving the Work, but
      excluding communication that is conspicuously marked or otherwise
      designated in writing by the copyright owner as "Not a Contribution."

      "Contributor" shall mean Licensor and any individual or Legal Entity
      on behalf of whom a Contribution has been received by Licensor and
      subsequently incorporated within the Work.

   2. Grant of Copyright License. Subject to the terms and conditions of
      this License, each Contributor hereby grants to You a perpetual,
      worldwide, non-exclusive, no-charge, royalty-free, irrevocable
      copyright license to reproduce, prepare Derivative Works of,
      publicly display, publicly perform, sublicense, and distribute the
      Work and such Derivative Works in Source or Object form.

   3. Grant of Patent License. Subject to the terms and conditions of
      this License, each Contributor hereby grants to You a perpetual,
      worldwide, non-exclusive, no-charge, royalty-free, irrevocable
      (except as stated in this section) patent license to make, have made,
      use, offer to sell, sell, import, and otherwise transfer the Work,
      where such license applies only to those patent claims licensable
      by such Contributor that are necessarily infringed by their
      Contribution(s) alone or by combination of their Contribution(s)
      with the Work to which such Contribution(s) was submitted. If You
      institute patent litigation against any entity (including a
      cross-claim or counterclaim in a lawsuit) alleging that the Work
      or a Contribution incorporated within the Work constitutes direct
      or contributory patent infringement, then any patent licenses
      granted to You under this License for that Work shall terminate
      as of the date such litigation is filed.

   4. Redistribution. You may reproduce and distribute copies of the
      Work or Derivative Works thereof in any medium, with or without
      modifications, and in Source or Object form, provided that You
      meet the following conditions:

      (a) You must give any other recipients of the Work or
          Derivative Works a copy of this License; and

      (b) You must cause any modified files to carry prominent notices
          stating that You changed the files; and

      (c) You must retain, in the Source form of any Derivative Works
          that You distribute, all copyright, patent, trademark, and
          attribution notices from the Source form of the Work,
          excluding those notices that do not pertain to any part of
          the Derivative Works; and

      (d) If the Work includes a "NOTICE" text file as part of its
          distribution, then any Derivative Works that You distribute must
          include a readable copy of the attribution notices contained
          within such NOTICE file, excluding those notices that do not
          pertain to any part of the Derivative Works, in at least one
          of the following places: within a NOTICE text file distributed
          as part of the Derivative Works; within the Source form or
          documentation, if provided along with the Derivative Works; or,
          within a display generated by the Derivative Works, if and
          wherever such third-party notices normally appear. The contents
          of the NOTICE file are for informational purposes only and
          do not modify the License. You may add Your own attribution
          notices within Derivative Works that You distribute, alongside
          or as an addendum to the NOTICE text from the Work, provided
          that such additional attribution notices cannot be construed
          as modifying the License.

      You may add Your own copyright statement to Your modifications and
      may provide additional or different license terms and conditions
      for use, reproduction, or distribution of Your modifications, or
      for any such Derivative Works as a whole, provided Your use,
      reproduction, and distribution of the Work otherwise complies with
      the conditions stated in this License.

   5. Submission of Contributions. Unless You explicitly state otherwise,
      any Contribution intentionally submitted for inclusion in the Work
      by You to the Licensor shall be under the terms and conditions of
      this License, without any additional terms or conditions.
      Notwithstanding the above, nothing herein shall supersede or modify
      the terms of any separate license agreement you may have executed
      with Licensor regarding such Contributions.

   6. Trademarks. This License does not grant permission to use the trade
      names, trademarks, service marks, or product names of the Licensor,
      except as required for reasonable and customary use in describing the
      origin of the Work and reproducing the content of the NOTICE file.

   7. Disclaimer of Warranty. Unless required by applicable law or
      agreed to in writing, Licensor provides the Work (and each
      Contributor provides its Contributions) on an "AS IS" BASIS,
      WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or
      implied, including, without limitation, any warranties or conditions
      of TITLE, NON-INFRINGEMENT, MERCHANTABILITY, or FITNESS FOR A
      PARTICULAR PURPOSE. You are solely responsible for determining the
      appropriateness of using or redistributing the Work and assume any
      risks associated with Your exercise of permissions under this License.

   8. Limitation of Liability. In no event and under no legal theory,
      whether in tort (including negligence), contract, or otherwise,
      unless required by applicable law (such as deliberate and grossly
      negligent acts) or agreed to in writing, shall any Contributor be
      liable to You for damages, including any direct, indirect, special,
      incidental, or consequential damages of any character arising as a
      result of this License or out of the use or inability to use the
      Work (including but not limited to damages for loss of goodwill,
      work stoppage, computer failure or malfunction, or any and all
      other commercial damages or losses), even if such Contributor
      has been advised of the possibility of such damages.

   9. Accepting Warranty or Additional Liability. While redistributing
      the Work or Derivative Works thereof, You may choose to offer,
      and charge a fee for, acceptance of support, warranty, indemnity,
      or other liability obligations and/or rights consistent with this
      License. However, in accepting such obligations, You may act only
      on Your own behalf and on Your sole responsibility, not on behalf
      of any other Contributor, and only if You agree to indemnify,
      defend, and hold each Contributor harmless for any liability
      incurred by, or claims asserted against, such Contributor by reason
      of your accepting any such warranty or additional liability.

   END OF TERMS AND CONDITIONS
```

### 5.2 MIT License (`MIT`)

Applies to `rusqlite`, `libsqlite3-sys`, `tracing`, `tracing-core`, `zmij`, `dpi` (`libm`
portions), and all dual-licensed crates offering `MIT` listed in Section 3 (with each
component's respective copyright notice preserved in Section 2, Section 3, and Section 4):

```text
Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

### 5.3 zlib License (`Zlib`)

Applies to `foldhash` v0.2.0 (`Copyright (c) 2024 Orson Peters`) and multi-licensed crates
offering `Zlib` (`bytemuck`, `bytemuck_derive`, `cursor-icon`, `raw-window-handle`):

```text
This software is provided 'as-is', without any express or implied warranty. In
no event will the authors be held liable for any damages arising from the use of
this software.

Permission is granted to anyone to use this software for any purpose, including
commercial applications, and to alter it and redistribute it freely, subject to
the following restrictions:

1. The origin of this software must not be misrepresented; you must not claim
   that you wrote the original software. If you use this software in a product,
   an acknowledgment in the product documentation would be appreciated but is
   not required.

2. Altered source versions must be plainly marked as such, and must not be
   misrepresented as being the original software.

3. This notice may not be removed or altered from any source distribution.
```

### 5.4 Unicode License v3 (`Unicode-3.0`)

Reproduced verbatim from `unicode-ident` v1.0.27 (`LICENSE-UNICODE`):

```text
UNICODE LICENSE V3

COPYRIGHT AND PERMISSION NOTICE

Copyright © 1991-2023 Unicode, Inc.

NOTICE TO USER: Carefully read the following legal agreement. BY
DOWNLOADING, INSTALLING, COPYING OR OTHERWISE USING DATA FILES, AND/OR
SOFTWARE, YOU UNEQUIVOCALLY ACCEPT, AND AGREE TO BE BOUND BY, ALL OF THE
TERMS AND CONDITIONS OF THIS AGREEMENT. IF YOU DO NOT AGREE, DO NOT
DOWNLOAD, INSTALL, COPY, DISTRIBUTE OR USE THE DATA FILES OR SOFTWARE.

Permission is hereby granted, free of charge, to any person obtaining a
copy of data files and any associated documentation (the "Data Files") or
software and any associated documentation (the "Software") to deal in the
Data Files or Software without restriction, including without limitation
the rights to use, copy, modify, merge, publish, distribute, and/or sell
copies of the Data Files or Software, and to permit persons to whom the
Data Files or Software are furnished to do so, provided that either (a)
this copyright and permission notice appear with all copies of the Data
Files or Software, or (b) this copyright and permission notice appear in
associated Documentation.

THE DATA FILES AND SOFTWARE ARE PROVIDED "AS IS", WITHOUT WARRANTY OF ANY
KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT OF
THIRD PARTY RIGHTS.

IN NO EVENT SHALL THE COPYRIGHT HOLDER OR HOLDERS INCLUDED IN THIS NOTICE
BE LIABLE FOR ANY CLAIM, OR ANY SPECIAL INDIRECT OR CONSEQUENTIAL DAMAGES,
OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS,
WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION,
ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THE DATA
FILES OR SOFTWARE.

Except as contained in this notice, the name of a copyright holder shall
not be used in advertising or otherwise to promote the sale, use or other
dealings in these Data Files or Software without prior written
authorization of the copyright holder.
```

### 5.5 BSD 3-Clause License (Chromium Portions of `accesskit*`)

Applies to Chromium-derived code inside `accesskit` v0.25.2, `accesskit_consumer` v0.39.2, and
`accesskit_windows` v0.35.2 (`Copyright 2018, 2021 The Chromium Authors. All rights reserved.`):

```text
Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

   * Redistributions of source code must retain the above copyright
notice, this list of conditions and the following disclaimer.
   * Redistributions in binary form must reproduce the above
copyright notice, this list of conditions and the following disclaimer
in the documentation and/or other materials provided with the
distribution.
   * Neither the name of Google Inc. nor the names of its
contributors may be used to endorse or promote products derived from
this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

### 5.6 The Unlicense (`Unlicense`)

Applies to `memchr` v2.8.3 (dual-licensed `Unlicense OR MIT`):

```text
This is free and unencumbered software released into the public domain.

Anyone is free to copy, modify, publish, use, compile, sell, or
distribute this software, either in source code form or as a compiled
binary, for any purpose, commercial or non-commercial, and by any
means.

In jurisdictions that recognize copyright laws, the author or authors
of this software dedicate any and all copyright interest in the
software to the public domain. We make this dedication for the benefit
of the public at large and to the detriment of our heirs and
successors. We intend this dedication to be an overt act of
relinquishment in perpetuity of all present and future rights to this
software under copyright law.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

For more information, please refer to <http://unlicense.org/>
```

### 5.7 SQLite Public Domain Dedication (`SQLite 3.54.1`)

Reproduced verbatim from the bundled SQLite `3.54.1` amalgamation header (`sqlite3.h`) inside
`libsqlite3-sys` v0.40.0:

```text
The author disclaims copyright to this source code.  In place of
a legal notice, here is a blessing:

   May you do good and not evil.
   May you find forgiveness for yourself and forgive others.
   May you share freely, never taking more than you give.
```

### 5.8 W3C Software and Document Notice and License (`winit` & `cursor-icon`)

Applies to the W3C UI Events KeyboardEvent key & code Values portions of `winit` v0.30.13
(`src/keyboard.rs`, see Section 4.4) and the W3C CSS Basic User Interface Module Level 3
(`#cursor`) portions of `cursor-icon` v1.2.0 (`src/lib.rs`, see Section 4.5). Reproduced verbatim
from `winit` v0.30.13 `src/keyboard.rs`:

```text
--------- BEGINNING OF W3C LICENSE --------------------------------------------------------------

License

By obtaining and/or copying this work, you (the licensee) agree that you have read, understood,
and will comply with the following terms and conditions.

Permission to copy, modify, and distribute this work, with or without modification, for any
purpose and without fee or royalty is hereby granted, provided that you include the following on
ALL copies of the work or portions thereof, including modifications:

- The full text of this NOTICE in a location viewable to users of the redistributed or derivative
  work.
- Any pre-existing intellectual property disclaimers, notices, or terms and conditions. If none
  exist, the W3C Software and Document Short Notice should be included.
- Notice of any changes or modifications, through a copyright statement on the new code or
  document such as "This software or document includes material copied from or derived from
  [title and URI of the W3C document]. Copyright © [YEAR] W3C® (MIT, ERCIM, Keio, Beihang)."

Disclaimers

THIS WORK IS PROVIDED "AS IS," AND COPYRIGHT HOLDERS MAKE NO REPRESENTATIONS OR WARRANTIES,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO, WARRANTIES OF MERCHANTABILITY OR FITNESS FOR
ANY PARTICULAR PURPOSE OR THAT THE USE OF THE SOFTWARE OR DOCUMENT WILL NOT INFRINGE ANY THIRD
PARTY PATENTS, COPYRIGHTS, TRADEMARKS OR OTHER RIGHTS.

COPYRIGHT HOLDERS WILL NOT BE LIABLE FOR ANY DIRECT, INDIRECT, SPECIAL OR CONSEQUENTIAL DAMAGES
ARISING OUT OF ANY USE OF THE SOFTWARE OR DOCUMENT.

The name and trademarks of copyright holders may NOT be used in advertising or publicity
pertaining to the work without specific, written prior permission. Title to copyright in this
work will at all times remain with copyright holders.

--------- END OF W3C LICENSE --------------------------------------------------------------------
```
