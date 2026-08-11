//! Read-only request capability and cost inspection.

use databento::{
    dbn::Schema,
    historical::metadata::{DatasetRange, GetCostParams},
};
use serde::Serialize;

use super::cache::cache_path;
use super::client::{client_from_env, map_api_error};
use super::manifest::format_utc;
use super::request::DatabentoFetchConfig;
use crate::events::{Error, Result};

/// Read-only request capability and cost inspection.
#[derive(Clone, Debug, Serialize)]
pub struct DatabentoInspection {
    /// Requested dataset.
    pub dataset: String,
    /// Requested OHLCV schema.
    pub requested_schema: String,
    /// Schemas currently advertised for the dataset.
    pub available_schemas: Vec<String>,
    /// Entitled dataset start in UTC.
    pub dataset_start: String,
    /// Entitled dataset end in UTC.
    pub dataset_end: String,
    /// Requested schema start in UTC.
    pub schema_start: String,
    /// Requested schema end in UTC.
    pub schema_end: String,
    /// Whether point-in-time definition records are advertised.
    pub definitions_available: bool,
    /// Definition request estimate when definition import was requested.
    pub definition_estimated_cost_usd: Option<f64>,
    /// Exact request cost estimate in USD.
    pub estimated_cost_usd: f64,
    /// Cache path a paid fetch would use.
    pub planned_cache_path: String,
}

pub(super) async fn inspect_request(cfg: &DatabentoFetchConfig) -> Result<DatabentoInspection> {
    let mut client = client_from_env()?;
    let mut available_schemas = client
        .metadata()
        .list_schemas(&cfg.dataset)
        .await
        .map_err(map_api_error)?;
    available_schemas.sort_by_key(|schema| schema.as_str());
    let range = client
        .metadata()
        .get_dataset_range(&cfg.dataset)
        .await
        .map_err(map_api_error)?;
    let schema_range = validate_inspection(cfg, &available_schemas, &range)?;
    let params = GetCostParams::builder()
        .dataset(&cfg.dataset)
        .symbols(cfg.symbols.clone())
        .schema(cfg.schema.as_dbn())
        .date_time_range(cfg.start..cfg.end)
        .stype_in(cfg.stype_in.as_dbn())
        .build();
    let market_data_cost_usd = client
        .metadata()
        .get_cost(&params)
        .await
        .map_err(map_api_error)?;
    let definition_estimated_cost_usd = if cfg.import_definitions {
        let definition_range = range
            .range_by_schema
            .get(&Schema::Definition)
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "databento dataset '{}' does not advertise point-in-time definitions",
                    cfg.dataset
                ))
            })?;
        if cfg.start < definition_range.start || cfg.end > definition_range.end {
            return Err(Error::Invalid(format!(
                "databento definition request {}..{} falls outside entitled range {}..{}",
                cfg.start, cfg.end, definition_range.start, definition_range.end
            )));
        }
        let definition_params = GetCostParams::builder()
            .dataset(&cfg.dataset)
            .symbols(cfg.symbols.clone())
            .schema(Schema::Definition)
            .date_time_range(cfg.start..cfg.end)
            .stype_in(cfg.stype_in.as_dbn())
            .build();
        Some(
            client
                .metadata()
                .get_cost(&definition_params)
                .await
                .map_err(map_api_error)?,
        )
    } else {
        None
    };
    Ok(DatabentoInspection {
        dataset: cfg.dataset.clone(),
        requested_schema: cfg.schema.as_str().into(),
        available_schemas: available_schemas
            .iter()
            .map(|schema| schema.as_str().to_string())
            .collect(),
        dataset_start: format_utc(range.start)?,
        dataset_end: format_utc(range.end)?,
        schema_start: format_utc(schema_range.start)?,
        schema_end: format_utc(schema_range.end)?,
        definitions_available: available_schemas.contains(&Schema::Definition),
        definition_estimated_cost_usd,
        estimated_cost_usd: market_data_cost_usd
            + definition_estimated_cost_usd.unwrap_or_default(),
        planned_cache_path: cache_path(cfg).display().to_string(),
    })
}

fn validate_inspection<'a>(
    cfg: &DatabentoFetchConfig,
    schemas: &[Schema],
    range: &'a DatasetRange,
) -> Result<&'a databento::historical::DateTimeRange> {
    let schema = cfg.schema.as_dbn();
    if !schemas.contains(&schema) {
        return Err(Error::Invalid(format!(
            "databento dataset '{}' does not advertise schema '{}'",
            cfg.dataset,
            cfg.schema.as_str()
        )));
    }
    let schema_range = range.range_by_schema.get(&schema).ok_or_else(|| {
        Error::Invalid(format!(
            "databento dataset '{}' did not return an entitled range for schema '{}'",
            cfg.dataset,
            cfg.schema.as_str()
        ))
    })?;
    if cfg.start < schema_range.start || cfg.end > schema_range.end {
        return Err(Error::Invalid(format!(
            "databento request {}..{} falls outside entitled {} range {}..{}",
            cfg.start,
            cfg.end,
            cfg.schema.as_str(),
            schema_range.start,
            schema_range.end
        )));
    }
    Ok(schema_range)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::databento::request::parse_datetime;
    use crate::data::databento::test_util::cfg;

    #[test]
    fn inspection_rejects_unavailable_schema_before_cost_or_download() {
        let config = cfg();
        let range = DatasetRange {
            start: parse_datetime("01-01-2020").unwrap(),
            end: parse_datetime("01-01-2026").unwrap(),
            range_by_schema: std::collections::HashMap::new(),
        };
        let error = validate_inspection(&config, &[Schema::Trades], &range).unwrap_err();
        assert!(error.to_string().contains("does not advertise schema"));
    }

    #[test]
    fn inspection_rejects_out_of_range_request() {
        let config = cfg();
        let schema = config.schema.as_dbn();
        let range = DatasetRange {
            start: parse_datetime("01-01-2025").unwrap(),
            end: parse_datetime("01-15-2025").unwrap(),
            range_by_schema: std::collections::HashMap::from([(
                schema,
                databento::historical::DateTimeRange {
                    start: parse_datetime("01-01-2025").unwrap(),
                    end: parse_datetime("01-15-2025").unwrap(),
                },
            )]),
        };
        let error = validate_inspection(&config, &[schema], &range).unwrap_err();
        assert!(error.to_string().contains("outside entitled"));
    }
}
