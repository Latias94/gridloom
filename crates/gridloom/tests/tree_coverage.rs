use gridloom::{
    Aggregation, EffectQueue, FieldId, FilterExpr, FilterId, FilterOp, GridEngine, GridError,
    OwnedTreeSource, OwnedValue, PlanError, SourceId, SubtreeCoverage, TreeTopologySource,
};

#[test]
fn incomplete_owned_tree_branches_cannot_supply_local_grouping_or_filtering() {
    let mut source = OwnedTreeSource::new(SourceId(1), 1);
    let root = source.insert_entity(vec![OwnedValue::Bool(true)]);
    let root = source.attach_occurrence(root, None, 0);
    let child = source.insert_entity(vec![OwnedValue::Bool(false)]);
    let child = source.attach_occurrence(child, Some(root), 0);
    assert!(source.is_complete());
    let mut grid = GridEngine::new(Vec::new(), 20).unwrap();
    let mut effects = EffectQueue::new(4);
    let field = FieldId(0);
    for coverage in [SubtreeCoverage::Partial, SubtreeCoverage::Unknown] {
        source.set_child_coverage(child, coverage, true);
        assert!(!source.is_complete());
        grid.set_group_by(vec![field]).unwrap();
        assert_eq!(
            grid.prepare(&source, &mut effects).unwrap_err(),
            GridError::Plan(PlanError::UnsupportedGrouping)
        );
        grid.set_group_by(Vec::new()).unwrap();
        grid.set_filter(Some((
            FilterId(1),
            FilterExpr::Predicate {
                field,
                op: FilterOp::NotNull,
            },
        )));
        assert_eq!(
            grid.prepare(&source, &mut effects).unwrap_err(),
            GridError::Plan(PlanError::UnsupportedTreeClosure)
        );
        assert!(grid.prepared().is_none());
    }
    source.set_child_coverage(child, SubtreeCoverage::Complete, false);
    assert!(source.is_complete());
    grid.set_group_by(vec![field]).unwrap();
    grid.prepare(&source, &mut effects).unwrap();
    assert_eq!(
        grid.footer_aggregates(&source, &[(field, Aggregation::CountRows)])
            .unwrap(),
        [OwnedValue::UInt(2)]
    );
}
