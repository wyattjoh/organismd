fn main() {
    println!("cargo:rerun-if-changed=src/workerd/workerd.capnp");
    println!("cargo:rerun-if-changed=src/workerd/filter.capnp");
    println!("cargo:rerun-if-changed=src/workerd/frames.capnp");
    capnpc::CompilerCommand::new()
        .file("src/workerd/workerd.capnp")
        .file("src/workerd/filter.capnp")
        .file("src/workerd/frames.capnp")
        .src_prefix("src/workerd")
        .run()
        .expect("compile workerd's Config and log schemas");
}
