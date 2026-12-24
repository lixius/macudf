# Third-Party Notices

MacUDF itself is licensed under the MIT License and has **zero external Cargo or SwiftPM dependencies**.

## macFUSE (Optional Runtime Integration)

MacUDF does **not** statically link against or redistribute macFUSE binaries in this repository.
At runtime, MacUDF can optionally load an existing installation of **macFUSE 5** via `dlopen()`,
or—at the user's explicit request in this non-commercial open-source application—download the
official Apple-signed macFUSE 5 installer directly from the official GitHub Releases page
(`https://github.com/macfuse/macfuse/releases`) after verifying its SHA-256 checksum and
Apple Developer Installer signature (`Team ID: 3T5GSNBU6W`).

The macFUSE license notice is reproduced below in accordance with its terms:

> Copyright (c) 2011-2026 Benjamin Fleischer
> All rights reserved.
>
> Redistribution and use in source and binary forms, with or without modification, are permitted
> provided that the following conditions are met:
>
> 1. Redistributions of source code must retain the above copyright notice, this list of conditions
>    and the following disclaimer.
> 2. Redistributions in binary form must reproduce the above copyright notice, this list of
>    conditions and the following disclaimer in the documentation and/or other materials provided
>    with the distribution.
> 3. Neither the name of the copyright holder nor the names of its contributors may be used to
>    endorse or promote products derived from this software without specific prior written
>    permission.
> 4. Redistributions in binary form, bundled with commercial software, are not allowed without
>    specific prior written permission. This includes the automated download or installation or
>    both of the binary form in the context of commercial software.
>
> THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR
> IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND
> FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER OR
> CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR
> CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
> SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
> THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR
> OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE
> POSSIBILITY OF SUCH DAMAGE.
