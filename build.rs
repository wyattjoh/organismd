fn main() {
    println!("cargo:rerun-if-changed=src/workerd/workerd.capnp");
    capnpc::CompilerCommand::new()
        .file("src/workerd/workerd.capnp")
        .src_prefix("src/workerd")
        .run()
        .expect("compile the pinned workerd Config schema");
}
