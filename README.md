# batbut

Lightweight Browser Engine

Engine browser ringan yang ditulis sendiri dalam Rust. Targetnya web berbasis
dokumen (Wikipedia, blog, berita, dokumentasi) dengan pemakaian memori dan CPU
sekecil mungkin, bukan kompatibilitas penuh dengan Chromium.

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

Jangan dipakai untuk login atau perbankan sebelum tahap 7 selesai, karena belum
ada sandbox.

## Tahapan

| Tahap | Yang dikerjakan | Tanda selesai | Status |
|---|---|---|---|
| 1 | HTML lokal → DOM → layout blok → jendela | Judul dan paragraf tampil | Selesai (v0.1.0) |
| 2 | Cascade CSS, box model, teks inline | Artikel sederhana tampil rapi | Selesai (v0.2.0) |
| 3 | HTTP/HTTPS, gambar, cache | Bisa membuka `example.com` | Berikutnya |
| 4 | Gulir, klik link, riwayat, form | Bisa menjelajah antarhalaman | |
| 5 | Flexbox, tabel, position, grid | Wikipedia terbaca baik | |
| 6 | QuickJS, API DOM, event loop | Situs dengan JavaScript ringan berfungsi | |
| 7 | Tab, proses terpisah, sandbox | Satu tab crash, yang lain tetap hidup | |
| 8 | Web Platform Tests dan benchmark RAM/CPU | Ada angka pembanding dengan Edge | |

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
