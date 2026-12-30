use super::*;
use tokio::io::BufReader;

#[tokio::test]
async fn bounded_lsp_header_rejects_oversized_line_and_aggregate_headers() {
    // 1. Oversized single header line (> 8 KiB) rejected immediately.
    let huge_line = format!("X-Long: {}\r\nContent-Length: 2\r\n\r\n{{}}", "a".repeat(MAX_HEADER_LINE_BYTES + 256));
    let mut r1 = BufReader::new(huge_line.as_bytes());
    let e1 = read_lsp_frame(&mut r1).await.expect_err("oversized header line must fail");
    assert_eq!(e1.kind(), io::ErrorKind::InvalidData);
    assert!(e1.to_string().contains("8 KiB"), "{e1}");

    // 2. Oversized aggregate headers (> 16 KiB across many valid lines) rejected immediately.
    let mut many = String::new();
    for i in 0..40 {
        many.push_str(&format!("X-H{i}: {}\r\n", "b".repeat(500)));
    }
    many.push_str("Content-Length: 2\r\n\r\n{}");
    let mut r2 = BufReader::new(many.as_bytes());
    let e2 = read_lsp_frame(&mut r2).await.expect_err("oversized aggregate headers must fail");
    assert_eq!(e2.kind(), io::ErrorKind::InvalidData);
    assert!(e2.to_string().contains("16 KiB"), "{e2}");
}

#[tokio::test]
async fn generation_guarded_cleanup_never_clobbers_newer_server_generation() {
    let mut slot = ServerSlot::default();
    slot.generation = 2;
    slot.initialized = true;
    // Stale background cleanup task for generation 1 MUST be a strict no-op!
    slot.cleanup_if_generation(1, None).await.unwrap();
    assert_eq!(slot.generation, 2);
    assert!(slot.initialized, "stale-generation cleanup must never reset a newer slot");
    // Exact matching generation 2 cleans up cleanly.
    slot.cleanup_if_generation(2, None).await.unwrap();
    assert!(!slot.initialized);
}
