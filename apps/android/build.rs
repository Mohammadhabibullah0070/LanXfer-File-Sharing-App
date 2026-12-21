fn main() {
    // Reuse the single shared Direction B UI directly from apps/app/ui/ (zero duplication).
    slint_build::compile("../app/ui/main.slint").unwrap();
}
