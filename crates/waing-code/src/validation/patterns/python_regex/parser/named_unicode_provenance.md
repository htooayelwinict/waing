# Unicode name table provenance

The table was extracted from the local macOS arm64 CPython 3.13.13 interpreter installed by uv. The installation directory is `cpython-3.13.13-macos-aarch64-none`, its `BUILD` file reads `20260510`, and `unicodedata.unidata_version` is `15.1.0`. The resolved `bin/python3.13` SHA-256 is `d11876ee519fe3d8866fbbe3ff9e0d1987f21a1da9c634cddb002ed0655d0803`.

## Reproducing the data

1. Enumerate code points from U+0000 through U+10FFFF and read `unicodedata.name(chr(cp), None)`. For every present name, verify `unicodedata.lookup(name) == chr(cp)`. Omit the algorithmic `CJK UNIFIED IDEOGRAPH-` and `HANGUL SYLLABLE ` names. The remaining 34,828 names supply the canonical rows.
2. Obtain `unicodedata._ucnhash_CAPI` with `PyCapsule_GetPointer`, passing the capsule name `unicodedata._ucnhash_CAPI`. In this pinned build the first pointer in the capsule is the name function with C signature `int (uint32_t, char *, int, int)`. Use an ASCII buffer of 256 bytes and pass `1` as the last argument to expose aliases and sequences. Enumerate U+F0000 through U+F01D8, decode each returned name, and obtain its scalar with `ord(unicodedata.lookup(name))`. These 473 aliases add individual rows.
3. The same capsule exposes 461 sequence names at U+F0200 through U+F03CC. Verify the names resolve to multiple characters with `unicodedata.lookup` and that `re.compile` rejects them as `\N{…}`. Skip the sequence names.
4. Sort by the ASCII name. Write each name, one tab, the uppercase hexadecimal scalar without padding, and one LF. The 35,301 rows are 1,130,452 bytes with SHA-256 `1d58f2ed4115b2302fb4a2e6bc5f36a44700c5164982882989a1c8833e9d1480`.

The lookup module encodes the omitted CJK and Hangul names and the Tangut names exposed by `unicodedata.lookup`. For the numeric ranges, enumerate each code point from U+3000 through U+32FFF for CJK and U+16000 through U+18FFF for Tangut. Test the matching name prefix and uppercase unpadded hexadecimal scalar with `unicodedata.lookup`, then group consecutive successful lookups. The Hangul lookup uses the Unicode Hangul syllable name algorithm.

## Comparison with the official Unicode 15.1.0 release

The Unicode Consortium's [15.1.0 release page](https://www.unicode.org/versions/Unicode15.1.0/) links the [UCD download directory](https://www.unicode.org/Public/zipped/15.1.0/). The downloaded [UCD.zip](https://www.unicode.org/Public/zipped/15.1.0/UCD.zip) was 8,248,819 bytes with SHA-256 `cb1c663d053926500cd501229736045752713a066bd75802098598b7a7056177`.

| Archive member | SHA-256 |
| --- | --- |
| `ReadMe.txt` | `0d2da782ead4e85630d510f50808355e8c3355e670841d257dd1e6fbd40db9fa` |
| `UnicodeData.txt` | `2fc713e6a31a87c4850a37fe2caffa4218180fadb5de86b43a143ddb4581fb86` |
| `NameAliases.txt` | `fbf0e640bab36e165c4da5b6a98bdd963fcb4f923b5097f26f6f7f18b9678698` |
| `NamedSequences.txt` | `7700f03419912fc58c26962b6252e2fcac135240a26925440aff6a4c8b714795` |
| `extracted/DerivedName.txt` | `c5f39bd2049f8b03963a629a6cb9fa0371a46aebd7f057307773dfec28eea5ee` |
| `Jamo.txt` | `214ddb44864aef47109d68a9d4562b16f4e772b2553231e267f0d5e986817596` |

The 34,828 explicit scalar names from `UnicodeData.txt` match the non-algorithmic names in `extracted/DerivedName.txt`. Combining them with the 473 formal aliases from `NameAliases.txt` and serializing in the format above reproduces all 35,301 shipped rows byte for byte. All 461 entries in `NamedSequences.txt` contain multiple scalars and are absent from the table.

The matcher implements 97,668 CJK names, 6,145 Tangut names and 11,172 Hangul names algorithmically. The CJK and Tangut range expansions match `extracted/DerivedName.txt` exactly. The Hangul component names match `Jamo.txt`, and all generated syllable names match `extracted/DerivedName.txt`. The Khitan and Nushu names appear explicitly in `UnicodeData.txt` and remain table rows.

## Distribution notice sources

The notice inside the versioned ZIP is `ReadMe.txt`, dated 2023-08-28. It identifies the final UCD 15.1.0 data, carries the 2023 Unicode copyright notice and points to the [Unicode Terms of Use](https://www.unicode.org/terms_of_use.html). The archive has 72 entries and carries that reference in place of a standalone license file. The [versioned archive directory README](https://www.unicode.org/Public/zipped/15.1.0/ReadMe.txt) carries the same date and terms link.

The Consortium's [final Unicode 15.1 data release](https://github.com/unicode-org/unicodetools/releases/tag/final-15.1-20230908) points to commit `9595f090650e99e3e752b37a7a3866ac8a91999b`. Its `UnicodeData.txt`, `NameAliases.txt` and `NamedSequences.txt` are byte-identical to the archive members above. The [license at that exact commit](https://github.com/unicode-org/unicodetools/blob/9595f090650e99e3e752b37a7a3866ac8a91999b/LICENSE) is titled Unicode License V3 and carries “Copyright © 2001-2023 Unicode, Inc.” The [raw license](https://raw.githubusercontent.com/unicode-org/unicodetools/9595f090650e99e3e752b37a7a3866ac8a91999b/LICENSE) has SHA-256 `9ba0dc030e14ab692310b5395ea4f3a4921bcdbc1b9dbcebb1f81d83eb08f4e6`. The archive’s terms link currently points to the [live Unicode License V3 text](https://www.unicode.org/license.txt). Its retrieved 2026-12-20 bytes have SHA-256 `e7a93b009565cfce55919a381437ac4db883e9da2126fa28b91d12732bc53d96` and differ from the pinned license only in the copyright line.

The CPython table extraction and interpreter digest above document the local implementation source. The original CPython build inputs remain unverified. The interpreter’s local `lib/python3.13/LICENSE.txt` has SHA-256 `78b12c3a81360b357002334f0e70ea0e92eebf7a9b358805c03c48484945f3bb`. Its PSF v2 section follows.

### Python Software Foundation License Version 2

```text
PYTHON SOFTWARE FOUNDATION LICENSE VERSION 2
--------------------------------------------

1. This LICENSE AGREEMENT is between the Python Software Foundation
("PSF"), and the Individual or Organization ("Licensee") accessing and
otherwise using this software ("Python") in source or binary form and
its associated documentation.

2. Subject to the terms and conditions of this License Agreement, PSF hereby
grants Licensee a nonexclusive, royalty-free, world-wide license to reproduce,
analyze, test, perform and/or display publicly, prepare derivative works,
distribute, and otherwise use Python alone or in any derivative version,
provided, however, that PSF's License Agreement and PSF's notice of copyright,
i.e., "Copyright (c) 2001-2024 Python Software Foundation; All Rights Reserved"
are retained in Python alone or in any derivative version prepared by Licensee.

3. In the event Licensee prepares a derivative work that is based on
or incorporates Python or any part thereof, and wants to make
the derivative work available to others as provided herein, then
Licensee hereby agrees to include in any such work a brief summary of
the changes made to Python.

4. PSF is making Python available to Licensee on an "AS IS"
basis.  PSF MAKES NO REPRESENTATIONS OR WARRANTIES, EXPRESS OR
IMPLIED.  BY WAY OF EXAMPLE, BUT NOT LIMITATION, PSF MAKES NO AND
DISCLAIMS ANY REPRESENTATION OR WARRANTY OF MERCHANTABILITY OR FITNESS
FOR ANY PARTICULAR PURPOSE OR THAT THE USE OF PYTHON WILL NOT
INFRINGE ANY THIRD PARTY RIGHTS.

5. PSF SHALL NOT BE LIABLE TO LICENSEE OR ANY OTHER USERS OF PYTHON
FOR ANY INCIDENTAL, SPECIAL, OR CONSEQUENTIAL DAMAGES OR LOSS AS
A RESULT OF MODIFYING, DISTRIBUTING, OR OTHERWISE USING PYTHON,
OR ANY DERIVATIVE THEREOF, EVEN IF ADVISED OF THE POSSIBILITY THEREOF.

6. This License Agreement will automatically terminate upon a material
breach of its terms and conditions.

7. Nothing in this License Agreement shall be deemed to create any
relationship of agency, partnership, or joint venture between PSF and
Licensee.  This License Agreement does not grant permission to use PSF
trademarks or trade name in a trademark sense to endorse or promote
products or services of Licensee, or any third party.

8. By copying, installing or otherwise using Python, Licensee
agrees to be bound by the terms and conditions of this License
Agreement.
```
