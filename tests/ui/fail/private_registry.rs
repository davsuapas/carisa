#![allow(unused_imports)]
use carisa_core::tools::registry::ToolRegistry;

fn main() {
  let _ = std::any::type_name::<ToolRegistry>();
}
