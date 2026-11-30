// `detached` is taken only by `start_recipe` and `start_catalog_run`,
// never by `start` (ADRs 0102 and 0104; issue 3401).
fn start_async(connection: &goodfetch_collie_client::ClientConnection) {
    let _start = connection.start().detached();
}

fn start_blocking(connection: &goodfetch_collie_client::blocking::ClientConnection) {
    let _start = connection.start().detached();
}

fn main() {}
