# batbut

**Ringan dan aman.**

Lightweight Browser Engine: <https://batbut.github.io>

Engine browser yang ditulis sendiri dalam Rust untuk web berbasis dokumen
(Wikipedia, blog, berita, dokumentasi), bukan untuk kompatibilitas penuh dengan
Chromium.

- **Ringan:** memori dan CPU sekecil mungkin, dan CPU diam saat halaman tidak
  berubah.
- **Aman:** halaman web dianggap tidak tepercaya. Kode batbut sendiri tidak
  memakai `unsafe`, dan nantinya setiap tab berjalan di proses terpisah dengan
  sandbox.

## Memasang

Windows, di PowerShell:

```powershell
irm https://batbut.github.io/install.ps1 | iex
```

Linux dan macOS, di terminal:

```sh
curl -fsSL https://batbut.github.io/install.sh | sh
```

Tanpa `curl`, misalnya di Ubuntu Desktop:

```sh
wget -qO- https://batbut.github.io/install.sh | sh
```

Perintah yang sama juga untuk memperbarui. Tidak perlu hak administrator: satu
berkas ditaruh di `%LOCALAPPDATA%\Programs\batbut` atau `~/.local/bin`, dan hapus
berkas itu untuk mencopotnya. Tersedia untuk Windows 64-bit, Mac (Apple
silicon dan Intel), dan Linux x86-64 dengan glibc 2.34 ke atas (misalnya Ubuntu
22.04 dan Debian 12). Di Linux dengan X11, jendelanya juga butuh
`libxkbcommon-x11`.

## Mencoba

Buka situs web atau berkas di komputermu:

```
batbut example.com
batbut halaman.html
```

Atau jalankan dari kode sumber:

```
cargo run -- tests/pages/styled.html
```

Scroll dengan roda mouse, panah, Page Up/Down, spasi, Home, dan End. Link belum
bisa diklik (tahap 4).

Berkas yang diunduh disimpan paling banyak 100 MB di cache, sehingga isinya juga
menunjukkan situs yang pernah dibuka. Hapus foldernya kapan saja:
`%LOCALAPPDATA%\batbut` di Windows, `~/Library/Caches/batbut` di macOS, dan
`~/.cache/batbut` di Linux.

Keamanannya belum lengkap: jangan dipakai untuk login atau perbankan sebelum
tahap 7 selesai, karena belum ada sandbox.

## Roadmap

| Tahap | Yang dikerjakan | Tanda selesai | Status |
|---|---|---|---|
| 1 | HTML lokal → DOM → layout blok → jendela | Judul dan paragraf tampil | Selesai (v0.1.0) |
| 2 | Cascade CSS, box model, teks inline | Artikel sederhana tampil rapi | Selesai (v0.2.0) |
| 3 | HTTP/HTTPS, gambar, cache | Bisa membuka `example.com` | Selesai (v0.3.0) |
| 4 | Klik link, riwayat, form (scroll sudah jadi lebih dulu) | Bisa menjelajah antarhalaman | Berikutnya |
| 5 | Flexbox, tabel, position, grid | Wikipedia terbaca baik | |
| 6 | QuickJS, API DOM, event loop | Situs dengan JavaScript ringan berfungsi | |
| 7 | Tab, proses terpisah, sandbox | Satu tab crash, yang lain tetap hidup | |
| 8 | Web Platform Tests dan benchmark RAM/CPU | Ada angka pembanding dengan Edge | |

Setiap tahap harus menjaga kedua janji, ringan dan aman:

| Tahap | Ringan | Aman |
|---|---|---|
| 1 | Node DOM ringkas, CPU 0% saat diam | HTML rusak atau bersarang sangat dalam tidak membuat crash |
| 2 | Style dipakai bersama, 8 byte per glyph | Ukuran font dibatasi, waktu pencocokan selector tidak bisa meledak |
| 3 | Gambar di-decode sesuai ukuran tampil, hanya di dekat layar; script tidak diunduh | TLS lewat `rustls`, sertifikat selalu diperiksa; situs tidak bisa menjangkau jaringan lokal; gambar jahat tidak bisa menghabiskan memori |
| 4 | Hanya sampai sedikit di bawah layar yang dihitung, hanya yang terlihat yang digambar (sudah jadi) | Alamat asli situs selalu terlihat, peringatan saat form dikirim tanpa HTTPS |
| 5 | Hanya bagian yang berubah yang dihitung ulang | Batas ukuran dan kedalaman layout |
| 6 | QuickJS tanpa JIT, hemat memori | Batas memori dan waktu untuk setiap script |
| 7 | Tab lama dibekukan lalu dibuang sesuai anggaran memori | Setiap tab di proses terpisah dengan sandbox |
| 8 | Benchmark RAM dan CPU melawan Edge | Fuzzing untuk parser HTML, CSS, dan gambar |

## Seberapa ringan

Diukur pada binary rilis Windows, dari mulai sampai halaman tampil dan CPU diam.
Median dari 10 kali, jendela 800×600, Intel Core i7-3520M (2012), Windows 11:

| Halaman lokal | v0.2.1 | v0.3.0 |
|---|---|---|
| Artikel pendek: CPU | 0,34 detik | 0,18 detik |
| Artikel pendek: memori privat | 5,1 MB | 4,9 MB |
| HTML 1,2 MB: CPU | 1,12 detik | 0,27 detik |
| HTML 1,2 MB: memori privat | 21,2 MB | 12,4 MB |

Penghematannya dari dua hal: hanya font yang dipakai yang dibuka, dan layout
berhenti sedikit di bawah layar. Kedua halaman tanpa gambar. Perbandingan dengan
browser lain menyusul di tahap 8, saat fiturnya sudah lebih setara.

## Yang sudah didukung

- **HTML:** parsing HTML5 lengkap, termasuk yang tidak rapi, lewat `html5ever`.
  Form, video, dan iframe belum tampil.
- **Jaringan:** HTTP/1.1 dan HTTPS dengan gzip, redirect, cache di disk (RFC 9111),
  dan berbagai encoding teks. Tanpa cookie, Referer, dan proxy. Kunci enkripsi
  disepakati dengan cara yang tahan komputer kuantum (X25519MLKEM768) kalau
  servernya mendukung.
- **Gambar:** JPEG, PNG, GIF, dan WebP (frame pertama saja untuk animasi). Belum
  ada SVG, AVIF, `srcset`, dan gambar latar.
- **Selector:** tag, kelas, id, atribut, semua kombinator, `:nth-child()` dan
  sejenisnya, `:is()`, `:where()`, `:not()`.
- **CSS:** dari `<style>`, atribut `style`, dan `<link>`, tanpa `@import`: warna, latar, font, `line-height`, `text-align`, `text-decoration`,
  `white-space`, `list-style`, `margin`, `padding`, `border`, `width`,
  `max-width`, `box-sizing`, ukuran dan `vertical-align` gambar, dan `display` untuk blok, inline, dan daftar.
- **Belum:** `@media`, `var()`, `calc()`, `float`, `::before`/`::after`,
  `border-radius`, satuan `vh`/`vw`, dan padding atau border pada elemen inline.
