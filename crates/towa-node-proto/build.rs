use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../proto");
    let dir = root.join("towa/node/v1");
    let files: Vec<PathBuf> = ["node.proto", "data.proto"]
        .iter()
        .map(|f| dir.join(f))
        .collect();
    for f in &files {
        println!("cargo:rerun-if-changed={}", f.display());
    }
    // The data relayed (exec output and stdin, file chunks, port data) as `bytes::Bytes`:
    // decoded without a copy from the received buffer, and passed on as it is.
    let mut build = tonic_prost_build::configure();
    for field in [
        ".towa.node.v1.ExecRequest.stdin",
        ".towa.node.v1.Output.data",
        ".towa.node.v1.FileChunk.data",
        ".towa.node.v1.WriteFileRequest.data",
        ".towa.node.v1.PortRequest.data",
        ".towa.node.v1.PortResponse.data",
    ] {
        build = build.bytes(field);
    }
    build.compile_protos(&files, &[root])?;
    Ok(())
}
