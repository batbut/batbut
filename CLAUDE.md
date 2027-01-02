# batbut

Tagline: **Ringan dan aman.** Engine browser yang ditulis sendiri dalam Rust. Nama
engine, crate, dan binary: **batbut** (huruf kecil). Repo: `git@github.com:batbut/batbut.git`,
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
- Setiap push ke `main` yang lolos tes otomatis dibuatkan binary untuk Windows,
  Linux, Mac Apple silicon, dan Mac Intel, lalu tag dan GitHub Release. Jangan
  membuat tag secara manual.
- Nomor patch naik sendiri dari tag terakhir (`.github/next-version.sh`), tanpa
  commit balik ke `main`. Jadi `version` di `Cargo.toml` tidak ikut naik; binary
  rilis mendapat versinya lewat `BATBUT_VERSION` saat build.
- Untuk naik minor/major, ubah `version` di `Cargo.toml` dan `Cargo.lock`,
  misalnya ke `0.1.0`, lalu push.
- Push tanpa tag dan rilis: tulis `[skip ci]` di pesan commit (tes juga dilewati).
- Versi `0.x` dirilis sebagai pre-release.
- Rilis harus jalan di komputer yang bukan milik pengembang: binary Linux dibangun
  di `almalinux:9` (glibc 2.34; yang dibangun di `ubuntu-latest` gagal di Ubuntu
  24.04), dan binary Windows tanpa `VCRUNTIME140.dll` (`.cargo/config.toml`).
- Setelah rilis, CI memasangnya dengan perintah satu baris dari situs
  (`install.ps1` dan `install.sh` di repo `batbut.github.io`). Nama berkas rilis
  dan `SHA256SUMS` dipakai skrip itu, jadi ubah keduanya bersamaan.
- `actions/checkout` minimal v6.0.3, karena versi lama gagal di repo SHA-256.

## Arah desain

Target: web berbasis dokumen (Wikipedia, blog, berita, dokumentasi), bukan
kompatibilitas penuh dengan Chromium. Prioritasnya sesuai tagline: hemat memori
dan CPU, serta aman dari halaman yang tidak tepercaya. Target ringan dan aman per
tahap ada di `README.md`.

- Yang dihemat adalah CPU dan memori saat berjalan. Ukuran binary boleh naik beberapa
  MB kalau ada gunanya, misalnya `aws-lc-rs` untuk pertukaran kunci yang tahan
  komputer kuantum.
- Jangan menulis lebih ringan dari browser atau alat lain sebelum diukur sendiri.
- Kode sendiri tidak memakai `unsafe`.

- Tujuan lain selain jendela sendiri: terminal (`read`, `--tui`), agen AI (`open`, `click`, dan lainnya), dan
  menggantikan WebView2 di aplikasi lain (langkah W1-W6 di `README.md`). Rancangannya di
  repo `riset`, folder `desain`. Semua memakai engine yang sama, tanpa Chrome.
- JavaScript dari web tidak menyala sebelum ada sandbox (tahap 7).

- Buat sendiri: DOM, cascade style, layout, paint, manajemen tab.
- Pakai library: `html5ever`, `cssparser`, `cosmic-text`, `winit`, `softbuffer`,
  `ureq` + `rustls` (`aws-lc-rs`), dan decoder gambar tanpa `unsafe` (sudah dipakai),
  lalu QuickJS dan `tiny-skia` saat dibutuhkan (kotak biasa cukup digambar
  langsung). Jangan menulis TLS atau
  kriptografi sendiri.
- DOM disimpan dalam arena dengan indeks `u32`, bukan pointer per node.
- Style hasil hitungan dipakai bersama oleh elemen yang sama.
- Gambar di-decode sesuai ukuran tampil, hanya saat dekat layar.
- Gambar ulang hanya saat ada perubahan; layout dihitung inkremental.

## Kode

Alur: `html.rs` → `dom.rs` → `style.rs` → `layout.rs` → `paint.rs` → `window.rs`.
`page.rs` mengurus halaman dari alamat sampai siap ditata, memakai `loader.rs`
(thread yang hanya hidup saat ada pekerjaan) → `net.rs` → `cache.rs`; gambar di
`images.rs` dan `decode.rs`. `batbut read` (nama lamanya `--dump`) memakai jalur tanpa jendela: `page.rs` →
`read.rs` (DOM dan style menjadi teks) → `dump.rs`. Perintah tab ada di `tabs.rs`, dengan `forms.rs` (isian dan
pengiriman form), `cookies.rs`, `proxy.rs`, dan `shot.rs` (layout → PNG). Hanya `paint.rs`, `shot.rs`, dan
`window.rs` yang boleh tahu soal piksel, supaya engine bisa dipakai tanpa jendela.
CSS dibaca `css.rs`, selector dicocokkan `selector.rs`, font diatur `fonts.rs`, dan
gaya bawaan browser ada di `ua.css`.

- Jalankan: `cargo run -- tests/pages/styled.html`.
- Semua aturan tentang apa yang boleh dijangkau halaman ada di `net.rs`
  (`permitted`, `Addresses`, `CachingResolver`). Jangan membuka koneksi di tempat
  lain. `Client` punya dua agent: `public` hanya ke internet, `local` hanya ke
  jaringan sendiri. Agent yang mendapat jawaban yang menentukan `is_local`, bukan
  nama situsnya. Halaman dari server lokal tidak pernah disimpan di cache.
- Izin dari orang (`--local`, `--site`, `--proxy`, `--send`) hanya dibaca sebelum
  perintahnya, supaya izin `batbut read *` di program agen tidak ikut mengizinkan yang
  lain. Jangan pernah menerimanya sesudah perintah. `--local` dan `--site` ada di `Reach`
  (`net.rs`). Tanpa `--local`, `main.rs` hanya memeriksa apakah ada berkas
  atau folder di folder ini yang namanya sama dengan bagian pertama alamatnya (`is_here`);
  jalur lain bisa menghubungi komputer lain. Di cache, unduhan tanpa `--local` punya
  kunci berawalan `public`.
- Alamat internet milik komputer ini, dan jaringan IPv6 /64-nya, dihitung lokal
  (`route` di `net.rs`). Nama seperti `.local` dan `.lan` ditolak tanpa `--local` sebelum
  DNS ditanya.
- Proxy gagal tertutup: kalau diminta tetapi tidak bisa dipakai, tidak ada sambungan
  langsung sebagai gantinya. Dengan proxy, cache bersama dan pemeriksa sertifikat bawaan
  sistem tidak dipakai, dan nama situs tidak ditanyakan ke DNS dari sini.
- Setiap perintah tab adalah satu proses; keadaannya di `tabs/<N>/` di folder cache.
  Siapa pun yang memakai atau menutup tab harus memegang `lock`-nya dulu (`Tabs::wait`), dan yang
  menutup menghapus `state` lebih dulu. Kuncinya dilepas sebelum mencetak (`show`). Stylesheet
  yang tidak dijawab dicatat (`NO_ANSWER`) supaya tidak ditunggu lagi di setiap perintah. Halaman
  yang tampil hanya diganti oleh jawaban yang ada isinya.
  Nomor `[e12]` unik di semua tab, dan baru mulai dari 1 lagi setelah sehari tanpa tab.
  Hanya yang terlihat yang bisa diklik; kotak centang yang disembunyikan tetapi digambar oleh
  `<label>`-nya mendapat nomor di label itu. Tombol yang memuat label seperti itu tidak boleh
  ditulis ulang jadi satu nomor (`is_small_button`), karena nomor di dalamnya akan menunjuk ke
  teks lain. Teks halaman yang menirunya diubah. Isian disimpan sebagai `Edit` dan
  diulang setelah halamannya di-parse; `fingerprint` (hash isi berkasnya) memastikan halamannya
  masih sama, dan juga kunci untuk jawaban form, karena banyak jawaban bisa beralamat sama.
  `is_local` di `Place` menjaga supaya memuat ulang halaman internet tidak bisa menjangkau
  jaringan lokal.
- Yang bisa mengubah sesuatu di server (POST) hanya dikirim dengan `--send`, dan jawabannya
  tidak pernah diminta ulang. Kata sandi, nomor kartu, dan berkas tidak pernah diisi.
- Cookie hanya di tab dan hanya untuk dokumen, tidak pernah untuk gambar dan stylesheet.
- `skills/batbut/SKILL.md` adalah petunjuk untuk agen: perbarui kalau perintahnya berubah, lalu
  jalankan `.github/skill.sh` di repo situs, yang menyajikan salinannya.
- `visibility: hidden` ada di `Style::is_hidden`, dan anaknya bisa terlihat lagi. Tanyakan lewat
  `Styles::is_invisible` dan `is_missing`, yang dihitung sekali untuk seluruh halaman. `<html>` dan
  `<body>` selalu dianggap terlihat, karena ada halaman yang baru menampilkannya lewat script.
- Selector yang tidak bisa dinilai (`Part::Unsure`, misalnya `:has()`) tidak pernah cocok,
  dan `:not()` di sekitarnya membuang aturannya. Jangan ditebak: teks yang tersembunyi bisa
  tampil, atau sebaliknya. `Part::State` untuk keadaan yang terbaca dari atribut, dan
  `Part::Never` untuk yang pasti tidak berlaku di halaman yang baru dibuka.
- Di `read.rs`, dua teks yang terpisah di layar tidak boleh menempel jadi satu angka, dan
  satu kata tidak boleh terbelah: lihat `Gap` dan `Width`.
- Aturan CSS yang bersarang menyimpan selector induknya di `Part::Parent`, dipakai bersama
  lewat `Rc`. Jangan menyalin selector induk ke setiap anak: `a, b { a, b { … } }` akan
  berlipat ganda. Setiap pemakaian induk mengurangi `room` sebanyak jumlah selectornya.
- Pembaca nilai CSS harus berhenti di `{`. Isi aturan dicoba dulu sebagai deklarasi, jadi
  nilai yang dibaca sampai habis membuat waktunya kuadratik (`background`, `font_family`).
- `<meta http-equiv=refresh>` hanya diikuti di `read` dan tab (`dump::Visitor`). Halaman
  berikutnya dibuka dengan halaman sebelumnya sebagai asal, jadi semua aturan halaman
  tetap berlaku.
- Yang dicetak ke stdout hanya isi halaman, dan ke stderr hanya kata-kata batbut.
  Semua teks dari halaman atau server lewat `text::Filter` atau `text::visible`
  sebelum dicetak. Arti kode keluar ada di `README.md`.
- `read.rs` tidak memakai layout atau font. Angka tidak boleh berubah arti: pangkat,
  catatan kaki, pecahan, dan sel tabel punya tes sendiri. Rumus dibaca dari yang terlihat,
  bukan dari `alttext` atau TeX, karena keduanya bisa berbeda tanpa ada yang tahu. Letak
  kode dicatat di `Reading::code`, jadi jangan mencari tiga backtick di dalam teks. Nomor
  tautan hanya ditambahkan saat mencetak (`dump.rs`), dan teks yang menirunya diubah.
- Semua yang bisa dibuat besar oleh halaman harus punya batas dan tes: `MAX_PARTS`
  (`html.rs` dan `css.rs`), `MAX_TIME` (`html.rs` dan `dump.rs`), `MAX_READING_SIZE`
  (`net.rs`), `MAX_TEXT`, `MAX_ADDRESS`, dan `MAX_ADDRESSES` (`read.rs`),
  `MAX_REFRESHES` dan `MAX_MARKS` (`dump.rs`), `MAX_WORK` (`selector.rs`),
  `MAX_STYLESHEET_TEXT`, `MAX_STYLESHEET_TIME`, dan `MAX_REFRESH_NODES` (`page.rs`),
  `MAX_WAITING_PIXELS` (`loader.rs`),
  `MAX_PARAGRAPH`, `MAX_SPANS`, dan `MAX_SAVED_BLOCKS` (`layout.rs`), `MAX_LAYERS`
  dan `MAX_GLYPH_BYTES` (`paint.rs`), `MAX_CONTROLS`, `MAX_TYPED`, `MAX_SENT`,
  `MAX_WORDS`, dan `MAX_FORM_NAME` (`forms.rs`), `MAX_NAME`, `MAX_ROLE`, `MAX_HINTS`, `MAX_OPTIONS`, `MAX_OPTION`, dan `MAX_BUTTON_NODES`
  (`read.rs`), `MAX_ROWS`, `MAX_COLUMNS`, `MAX_CHOSEN`, dan `MAX_DOTS` untuk kotak isian
  (`layout.rs`), `MAX_WIDTH`, `MAX_HEIGHT`, dan `MAX_TIME` (`shot.rs`), semua `MAX_` di
  `tabs.rs` (yang disimpan di disk) dan `cookies.rs`. Kalau batasnya tercapai, sisa halaman tampil
  lebih sederhana; halamannya tidak ditolak.
- User-Agent jujur menyebut batbut: `batbut/<versi> (+https://batbut.github.io)`.
  Situsnya ada di repo `git@github.com:batbut/batbut.github.io.git`, dan bagian
  "Pemilik situs" di sana menjelaskan perilaku jaringan batbut: perbarui kalau
  perilakunya berubah.
- Setiap format gambar baru di `decode.rs` harus memeriksa ukuran sebelum
  mengalokasikan memori, dan ikut dalam tes `broken_files_do_no_harm`.
- Tes jaringan (`tests/loading.rs`) memakai server di dalam tes, bukan internet.
- `idna_adapter` di `Cargo.lock` sengaja 1.0.0 supaya tabel Unicode ICU tidak
  ikut. Kalau `cargo update` menaikkannya:
  `cargo update -p idna_adapter --precise 1.0.0`.
- Menambah properti CSS: `Property`, `Declaration`, dan `longhand` di `css.rs`,
  lalu `Style` dan `compute` di `style.rs`.
- Tes layout (`tests/rendering.rs`) memakai font Ahem yang tiap glyph-nya kotak
  1em, jadi posisi bisa diperiksa persis tanpa bergantung pada font sistem.
- `Layout` berhenti sedikit di bawah layar dan dilanjutkan dengan `extend_to` saat
  di-scroll. Jaga supaya hanya menambah dari atas ke bawah: yang sudah terlihat
  tidak boleh bergeser. Posisi baca diingat lewat `Layout::anchor`, yang menghitung
  isi halaman tanpa spasi, jadi gambar yang datang atau gagal tidak menggesernya.
- Teks hanya memakai font yang didaftarkan lewat `Fonts::prepare` dan
  `add_fallbacks`. Jangan daftarkan semua font sistem: library teks membuka semuanya
  untuk setiap gaya baru (25-35 ms per gaya).
- Telusuri DOM dengan loop, bukan rekursi, supaya halaman yang bersarang sangat
  dalam tidak membuat stack overflow.
- Build rilis lambat karena LTO; untuk kerja harian cukup build debug.

## Tahapan

Hasil riset, desain, eksperimen, dan naskah artikel disimpan di repo privat
`git@github.com:batbut/riset.git`, yang juga menjadi kendali proyek: repo ini di-clone
di dalam foldernya. Jangan menautkan ke sana dari berkas publik.

Daftar tahap dan statusnya ada di `README.md`. Perbarui di sana setiap kali satu
tahap selesai, termasuk bagian "Yang sudah didukung", dan naikkan versi minor
(tahap 2 = v0.2.0, tahap 3 = v0.3.0, dan seterusnya).

Batasan yang sudah diketahui:

- CSS yang belum didukung tercantum di `README.md`. Dari aturan `@`, hanya `@layer`,
  `@supports`, dan `@media` tanpa syarat yang dibaca; yang lain dilewati utuh.
- Flex, grid, dan tabel masih ditumpuk sebagai blok biasa (tahap 5).
- `<sub>` dan `<sup>` tidak menambah tinggi baris seperti di Chromium.
- Style masih dihitung untuk seluruh halaman di awal, setelah semua stylesheet
  datang: paling lama 10 detik per berkas dan 20 detik untuk semuanya. Batas 20 detik
  hanya diperiksa saat sebuah berkas datang atau gagal, karena belum ada timer.
- Setiap gambar tanpa ukuran yang datang menata ulang paragrafnya dan semua di
  bawahnya, jadi halaman dengan ribuan gambar seperti itu masih boros CPU.
- Gambar yang gagal dimuat dan ukurannya sudah pasti tampil kosong, tanpa `alt`.
- Setiap start mengindeks semua font sistem (sekitar 60 ms CPU di Windows). Indeks
  yang disimpan di disk adalah penghematan berikutnya.
- Tombol End menata sisa halaman sekaligus: HTML 1,2 MB butuh sekitar 1,4 detik.
- `html5ever` melambat kuadratik pada tag yang tidak ditutup, jadi halaman seperti
  itu terpotong setelah 10 detik (`MAX_TIME` di `html.rs`). Selama itu jendelanya diam.
- `read` tidak membaca teks di dalam SVG, dan kehilangan pangkat di rumus KaTeX
  karena MathML-nya ada di kotak 1 piksel.
