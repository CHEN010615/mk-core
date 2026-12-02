use mk_ports::{CancelToken, ChunkId};

#[test]
fn cancelling_a_clone_is_visible_to_the_original() {
    let token = CancelToken::new();
    let worker_token = token.clone();
    assert!(!token.is_cancelled());
    std::thread::spawn(move || worker_token.cancel())
        .join()
        .unwrap();
    assert!(token.is_cancelled());
}

#[test]
fn chunk_id_depends_on_the_document_content_version_and_character_offset() {
    let id = ChunkId::from_document([1; 32], 2, 3);
    assert_eq!(id, ChunkId::from_document([1; 32], 2, 3));
    assert_ne!(id, ChunkId::from_document([0; 32], 2, 3));
    assert_ne!(id, ChunkId::from_document([1; 32], 3, 3));
    assert_ne!(id, ChunkId::from_document([1; 32], 2, 4));
}
