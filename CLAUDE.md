# batbut

Engine browser ringan yang ditulis sendiri dalam Rust. Nama engine, crate, dan
binary: **batbut** (huruf kecil). Repo: `git@github.com:batbut/batbut.git`,
branch `main`, publik.

## Aturan git

- Commit dan PR **tanpa trailer Claude**: jangan tambahkan `Co-Authored-By: Claude`,
  `Generated with Claude Code`, atau atribusi sejenis.
- Repo ini memakai format objek **SHA-256**. Ambil dengan `git clone`; kalau
  harus `git init`, pakai `--object-format=sha256`.
- Repo publik: jangan commit tangkapan layar atau berkas yang memuat data pribadi.

## Compile, test, dan rilis

Semuanya berjalan di GitHub Actions lewat `.github/workflows/ci.yml`:

- Setiap push ke `main` dan setiap PR: `cargo fmt --check`, `cargo clippy`, dan
  `cargo test` di Windows, Linux, dan macOS.
- Setiap push ke `main` yang lolos tes otomatis dibuatkan binary tiga platform,
  tag, dan GitHub Release. Jangan membuat tag secara manual.
- Nomor patch naik sendiri dari tag terakhir (`.github/next-version.sh`), tanpa
  commit balik ke `main`. Jadi `version` di `Cargo.toml` tidak ikut naik; binary
  rilis mendapat versinya lewat `BATBUT_VERSION` saat build.
- Untuk naik minor/major, ubah `version` di `Cargo.toml` dan `Cargo.lock`,
  misalnya ke `0.1.0`, lalu push.
- Push tanpa tag dan rilis: tulis `[skip ci]` di pesan commit (tes juga dilewati).
- Versi `0.x` dirilis sebagai pre-release.
- `actions/checkout` minimal v6.0.3, karena versi lama gagal di repo SHA-256.

## Arah desain

Target: web berbasis dokumen (Wikipedia, blog, berita, dokumentasi), bukan
kompatibilitas penuh dengan Chromium. Prioritasnya hemat memori dan CPU.

- Buat sendiri: DOM, cascade style, layout, paint, manajemen tab.
- Pakai library: `html5ever`, `cosmic-text`, `winit`, dan `softbuffer` (sudah
  dipakai), lalu `cssparser`, `tiny-skia`, `rustls`, dan QuickJS saat tahapnya
  tiba. Jangan menulis TLS atau kriptografi sendiri.
- DOM disimpan dalam arena dengan indeks `u32`, bukan pointer per node.
- Style hasil hitungan dipakai bersama oleh elemen yang sama.
- Gambar di-decode sesuai ukuran tampil, hanya saat dekat layar.
- Gambar ulang hanya saat ada perubahan; layout dihitung inkremental.

## Kode

Alur: `html.rs` → `dom.rs` → `style.rs` + `layout.rs` → `paint.rs` → `window.rs`.

- Jalankan: `cargo run -- tests/pages/article.html`.
- Tes layout (`tests/rendering.rs`) memakai font Ahem yang tiap glyph-nya kotak
  1em, jadi posisi bisa diperiksa persis tanpa bergantung pada font sistem.
- Telusuri DOM dengan loop, bukan rekursi, supaya halaman yang bersarang sangat
  dalam tidak membuat stack overflow.
- Build rilis lambat karena LTO; untuk kerja harian cukup build debug.

## Tahapan

1. HTML lokal → DOM → layout blok → jendela (selesai)
2. Cascade CSS, box model, teks inline
3. HTTP/HTTPS, gambar, cache
4. Scroll, link, riwayat, form
5. Flexbox, tabel, position, grid
6. QuickJS, API DOM, event loop
7. Tab, proses terpisah, sandbox
8. Web Platform Tests dan benchmark RAM/CPU

Status: tahap 1 selesai di v0.1.0. Berikutnya tahap 2.

Batasan yang sudah diketahui:

- `style.rs` masih gaya bawaan per elemen yang ditulis langsung; CSS halaman,
  tebal/miring di dalam paragraf, dan penanda daftar menunggu tahap 2.
- Halaman belum bisa digulir (tahap 4).
- Posisi glyph memakan sebagian besar memori di halaman besar: HTML 1,2 MB
  memakai sekitar 42 MB. Kandidat pertama untuk dihemat.
- `html5ever` melambat kuadratik pada elemen yang bersarang ribuan tingkat.
