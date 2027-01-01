# batbut

**Ringan dan aman.**

Lightweight Browser Engine

Engine browser yang ditulis sendiri dalam Rust untuk web berbasis dokumen
(Wikipedia, blog, berita, dokumentasi), bukan untuk kompatibilitas penuh dengan
Chromium.

- **Ringan:** memori dan CPU sekecil mungkin, dan CPU diam saat halaman tidak
  berubah.
- **Aman:** halaman web dianggap tidak tepercaya. Kode batbut sendiri tidak
  memakai `unsafe`, dan nantinya setiap tab berjalan di proses terpisah dengan
  sandbox.

## Mencoba

Unduh binary untuk Windows, Linux, atau macOS dari
[halaman rilis](https://github.com/batbut/batbut/releases), lalu buka berkas HTML
di komputermu:

```
batbut halaman.html
```

Atau jalankan dari kode sumber:

```
cargo run -- tests/pages/styled.html
```

Scroll dengan roda mouse, panah, Page Up/Down, spasi, Home, dan End.

Keamanannya belum lengkap: jangan dipakai untuk login atau perbankan sebelum
tahap 7 selesai, karena belum ada sandbox.

## Roadmap

| Tahap | Yang dikerjakan | Tanda selesai | Status |
|---|---|---|---|
| 1 | HTML lokal → DOM → layout blok → jendela | Judul dan paragraf tampil | Selesai (v0.1.0) |
| 2 | Cascade CSS, box model, teks inline | Artikel sederhana tampil rapi | Selesai (v0.2.0) |
| 3 | HTTP/HTTPS, gambar, cache | Bisa membuka `example.com` | Berikutnya |
| 4 | Klik link, riwayat, form (scroll sudah jadi lebih dulu) | Bisa menjelajah antarhalaman | |
| 5 | Flexbox, tabel, position, grid | Wikipedia terbaca baik | |
| 6 | QuickJS, API DOM, event loop | Situs dengan JavaScript ringan berfungsi | |
| 7 | Tab, proses terpisah, sandbox | Satu tab crash, yang lain tetap hidup | |
| 8 | Web Platform Tests dan benchmark RAM/CPU | Ada angka pembanding dengan Edge | |

Setiap tahap harus menjaga kedua janji, ringan dan aman:

| Tahap | Ringan | Aman |
|---|---|---|
| 1 | Node DOM ringkas, CPU 0% saat diam | HTML rusak atau bersarang sangat dalam tidak membuat crash |
| 2 | Style dipakai bersama, 8 byte per glyph | Ukuran font dibatasi, waktu pencocokan selector tidak bisa meledak |
| 3 | Gambar di-decode sesuai ukuran tampil | TLS lewat `rustls`, sertifikat selalu diperiksa |
| 4 | Hanya sampai sedikit di bawah layar yang dihitung, hanya yang terlihat yang digambar (sudah jadi) | Alamat asli situs selalu terlihat, peringatan saat form dikirim tanpa HTTPS |
| 5 | Hanya bagian yang berubah yang dihitung ulang | Batas ukuran dan kedalaman layout |
| 6 | QuickJS tanpa JIT, hemat memori | Batas memori dan waktu untuk setiap script |
| 7 | Tab lama dibekukan lalu dibuang sesuai anggaran memori | Setiap tab di proses terpisah dengan sandbox |
| 8 | Benchmark RAM dan CPU melawan Edge | Fuzzing untuk parser HTML, CSS, dan gambar |

## Yang sudah didukung

- **HTML:** parsing HTML5 lengkap, termasuk yang tidak rapi, lewat `html5ever`.
  Gambar, form, dan media belum tampil.
- **Selector:** tag, kelas, id, atribut, semua kombinator, `:nth-child()` dan
  sejenisnya, `:is()`, `:where()`, `:not()`.
- **CSS:** warna, latar, font, `line-height`, `text-align`, `text-decoration`,
  `white-space`, `list-style`, `margin`, `padding`, `border`, `width`,
  `max-width`, `box-sizing`, dan `display` untuk blok, inline, dan daftar.
- **Belum:** `@media`, `var()`, `calc()`, `float`, `::before`/`::after`,
  `border-radius`, gambar latar, dan padding atau border pada elemen inline.
