# Builds the vendored OpenSSL for Windows on ARM with its assembly (AES, SHA, GHASH in hardware).
# openssl-src always configures VC-WIN64-ARM, which has none; this swaps in OpenSSL's own
# VC-WIN64-CLANGASM-ARM (same MSVC C compiler, assembly by LLVM's clang-cl) as Perl starts
# Configure. Loaded through PERL5OPT by scripts/package-release.sh, for that build only.
package ApparitionClangAsm;
s/^VC-WIN64-ARM$/VC-WIN64-CLANGASM-ARM/ for @ARGV;
1;
