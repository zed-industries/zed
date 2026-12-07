use node_runtime::{NodeDiscoveryError, SystemNode};

#[test]
fn missing_configured_node_reports_its_path() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let executable = directory.path().join("missing-node");
    let result = smol::block_on(SystemNode::discover(Some(executable.clone()), None));
    assert!(matches!(result, Err(NodeDiscoveryError::NotFound { path, .. }) if path == executable));
    Ok(())
}
