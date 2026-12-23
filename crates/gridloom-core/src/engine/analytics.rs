use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use super::GridEngine;
use crate::analytics::{
    AggregateValue, Aggregation, ColumnFacets, FacetOrder, aggregate_rows, facets,
};
use crate::error::PlanError;
use crate::id::{FieldId, GroupId};
use crate::pipeline::PreparedView;
use crate::source::{DataCoverage, DataSource, OwnedValue, TreeTopologySource};

impl GridEngine {
    fn analytics_view(&self, source: &dyn DataSource) -> Result<&PreparedView, PlanError> {
        if self.dirty.affects_order() {
            return Err(PlanError::DirtyView);
        }
        let view = self.prepared().ok_or(PlanError::DirtyView)?;
        view.validate_lease(source)?;
        let live_topology_complete = source.topology().map(TreeTopologySource::is_complete);
        if !view.has_complete_analytics_membership()
            || source.capabilities().coverage != DataCoverage::Complete
            || source.count().exact().is_none()
            || live_topology_complete != view.is_tree().then_some(true)
        {
            return Err(PlanError::IncompleteData);
        }
        Ok(view)
    }

    pub fn group_aggregates(
        &self,
        source: &dyn DataSource,
        group: GroupId,
        requests: &[(FieldId, Aggregation)],
    ) -> Result<Vec<OwnedValue>, PlanError> {
        self.group_aggregates_exact(source, group, requests)?
            .into_iter()
            .map(AggregateValue::into_owned)
            .collect()
    }
    pub fn footer_aggregates(
        &self,
        source: &dyn DataSource,
        requests: &[(FieldId, Aggregation)],
    ) -> Result<Vec<OwnedValue>, PlanError> {
        self.footer_aggregates_exact(source, requests)?
            .into_iter()
            .map(AggregateValue::into_owned)
            .collect()
    }
    /// Evaluates the current query directly, even before preparation.
    pub fn column_facets_for_query(
        &self,
        source: &dyn DataSource,
        field: FieldId,
        order: FacetOrder,
    ) -> Result<ColumnFacets, PlanError> {
        crate::compute_column_facets(
            source,
            field,
            self.query.filter.as_ref().map(|(_, expr)| expr),
            order,
        )
    }
    /// Computes results in request order over the group's direct-match occurrences,
    /// including members hidden by group or tree folding.
    pub fn group_aggregates_exact(
        &self,
        source: &dyn DataSource,
        group: GroupId,
        requests: &[(FieldId, Aggregation)],
    ) -> Result<Vec<AggregateValue>, PlanError> {
        let view = self.analytics_view(source)?;
        let members = view
            .group_direct_matches(group)
            .ok_or(PlanError::UnknownGroup(group))?;
        aggregate_rows(
            source,
            members.iter().map(|member| Ok(member.row)),
            requests,
        )
    }

    /// Computes results in request order over distinct directly matched business rows.
    pub fn footer_aggregates_exact(
        &self,
        source: &dyn DataSource,
        requests: &[(FieldId, Aggregation)],
    ) -> Result<Vec<AggregateValue>, PlanError> {
        let view = self.analytics_view(source)?;
        if let Some(matches) = view.direct_matches() {
            let mut seen = BTreeSet::new();
            let rows = matches
                .iter()
                .filter_map(|entry| seen.insert(entry.row).then_some(Ok(entry.row)));
            aggregate_rows(source, rows, requests)
        } else if view.is_identity_flat() {
            let count = view.raw_count().exact().ok_or(PlanError::IncompleteData)?;
            aggregate_rows(
                source,
                (0..count).map(|ordinal| {
                    source
                        .row_at(ordinal)
                        .value()
                        .ok_or(PlanError::IncompleteData)
                }),
                requests,
            )
        } else {
            Err(PlanError::IncompleteData)
        }
    }

    /// Evaluates all remaining filter conjuncts against raw rows after excluding
    /// those depending solely on `field`, ordered deterministically by value.
    pub fn column_facets(
        &self,
        source: &dyn DataSource,
        field: FieldId,
    ) -> Result<ColumnFacets, PlanError> {
        self.column_facets_with_order(source, field, FacetOrder::ByValue)
    }

    /// Evaluates all remaining filter conjuncts against raw rows after excluding
    /// those depending solely on `field`, returning distinct values in `order`.
    pub fn column_facets_with_order(
        &self,
        source: &dyn DataSource,
        field: FieldId,
        order: FacetOrder,
    ) -> Result<ColumnFacets, PlanError> {
        let view = self.analytics_view(source)?;
        let count = view.raw_count().exact().ok_or(PlanError::IncompleteData)?;
        facets(
            source,
            count,
            field,
            view.query().filter.as_ref().map(|(_, expr)| expr),
            order,
        )
    }
}
