use super::store::GraphStore;
use crate::{
    error::Result,
    indexer::{go_fields::Inputs as GoInputs, go_receiver, python_receiver, ts_receiver},
};
use std::collections::HashMap;

impl GraphStore {
    pub(crate) fn go_inputs(&self) -> Result<GoInputs> {
        use rusqlite::OptionalExtension;
        let stored: Option<String> = self
            .conn
            .prepare_cached("SELECT value FROM index_metadata WHERE key='go_inputs'")?
            .query_row([], |r| r.get(0))
            .optional()?;
        Ok(stored
            .map(|v| serde_json::from_str(&v))
            .transpose()?
            .unwrap_or_default())
    }
    pub(crate) fn save_go_inputs(&self, inputs: &GoInputs) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO index_metadata(key,value) VALUES ('go_inputs',?1)",
            [serde_json::to_string(inputs)?],
        )?;
        Ok(())
    }

    fn load_receivers<T: serde::de::DeserializeOwned>(
        &self,
        sql: &str,
    ) -> Result<HashMap<String, T>> {
        let mut stmt = self.conn.prepare_cached(sql)?;
        let mut rows = stmt.query([])?;
        let mut out = HashMap::new();
        while let Some(row) = rows.next()? {
            out.insert(
                row.get(0)?,
                serde_json::from_str(&row.get::<_, String>(1)?)?,
            );
        }
        Ok(out)
    }

    pub(crate) fn go_declarations(&self) -> Result<HashMap<String, go_receiver::Declarations>> {
        self.load_receivers("SELECT file_path, facts FROM go_receivers")
    }
    pub(crate) fn save_go_declarations(
        &self,
        path: &str,
        facts: Option<&go_receiver::Declarations>,
    ) -> Result<()> {
        if let Some(facts) = facts {
            self.conn
                .prepare_cached(
                    "INSERT OR REPLACE INTO go_receivers(file_path,facts) VALUES(?1,?2)",
                )?
                .execute((path, serde_json::to_string(facts)?))?;
        } else {
            self.conn
                .prepare_cached("DELETE FROM go_receivers WHERE file_path=?1")?
                .execute([path])?;
        }
        Ok(())
    }

    pub(crate) fn receiver_gaps(&self) -> Result<(String, bool, bool)> {
        Ok(self.conn.prepare_cached("SELECT COALESCE((SELECT value FROM index_metadata WHERE key='ts_skipped_paths'),'[]'), EXISTS(SELECT 1 FROM index_metadata WHERE key='python_gap' AND value='1'), EXISTS(SELECT 1 FROM index_metadata WHERE key='rust_nominal_gap' AND value='1')")?
            .query_row([],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?)
    }
    fn set_flag(&self, key: &str, set: bool) -> Result<()> {
        if set {
            self.conn.execute(
                "INSERT OR REPLACE INTO index_metadata(key,value) VALUES(?1,'1')",
                [key],
            )?;
        } else {
            self.conn
                .execute("DELETE FROM index_metadata WHERE key=?1", [key])?;
        }
        Ok(())
    }
    pub(crate) fn save_rust_nominal_gap(&self, missing: bool) -> Result<()> {
        self.set_flag("rust_nominal_gap", missing)
    }
    pub(crate) fn save_python_gap(&self, missing: bool) -> Result<()> {
        self.set_flag("python_gap", missing)
    }
    pub(crate) fn save_rust_root_missing(&self, missing: bool) -> Result<()> {
        self.set_flag("rust_root_missing", missing)
    }
    pub(crate) fn rust_root_missing(&self) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM index_metadata WHERE key='rust_root_missing')",
            )?
            .query_row([], |r| r.get(0))?)
    }
    pub(crate) fn rust_package(
        &self,
    ) -> Result<Option<crate::indexer::rust_receiver::CargoTargets>> {
        use rusqlite::OptionalExtension;
        let raw: Option<String> = self
            .conn
            .prepare_cached("SELECT value FROM index_metadata WHERE key='rust_package'")?
            .query_row([], |r| r.get(0))
            .optional()?;
        Ok(raw.map(|s| serde_json::from_str(&s)).transpose()?)
    }
    pub(crate) fn save_rust_package(
        &self,
        meta: Option<&crate::indexer::rust_receiver::CargoTargets>,
    ) -> Result<()> {
        if let Some(value) = meta {
            self.conn.execute(
                "INSERT OR REPLACE INTO index_metadata(key,value) VALUES('rust_package',?1)",
                [serde_json::to_string(value)?],
            )?;
        } else {
            self.conn
                .execute("DELETE FROM index_metadata WHERE key='rust_package'", [])?;
        }
        Ok(())
    }
    pub(crate) fn save_ts_gaps(&self, gaps: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO index_metadata(key,value) VALUES ('ts_skipped_paths',?1)",
            [gaps],
        )?;
        Ok(())
    }
    pub(crate) fn ts_declarations(&self) -> Result<HashMap<String, ts_receiver::Declarations>> {
        self.load_receivers("SELECT file_path, facts FROM ts_receivers")
    }
    pub(crate) fn save_ts_declarations(
        &self,
        path: &str,
        facts: Option<&ts_receiver::Declarations>,
    ) -> Result<()> {
        if let Some(facts) = facts {
            self.conn
                .prepare_cached(
                    "INSERT OR REPLACE INTO ts_receivers(file_path,facts) VALUES(?1,?2)",
                )?
                .execute((path, serde_json::to_string(facts)?))?;
        } else {
            self.conn
                .prepare_cached("DELETE FROM ts_receivers WHERE file_path=?1")?
                .execute([path])?;
        }
        Ok(())
    }

    pub(crate) fn python_declarations(
        &self,
    ) -> Result<HashMap<String, python_receiver::Declarations>> {
        self.load_receivers("SELECT file_path, facts FROM python_receivers")
    }
    pub(crate) fn save_python_declarations(
        &self,
        path: &str,
        facts: Option<&python_receiver::Declarations>,
    ) -> Result<()> {
        if let Some(facts) = facts {
            self.conn
                .prepare_cached(
                    "INSERT OR REPLACE INTO python_receivers(file_path,facts) VALUES(?1,?2)",
                )?
                .execute((path, serde_json::to_string(facts)?))?;
        } else {
            self.conn
                .prepare_cached("DELETE FROM python_receivers WHERE file_path=?1")?
                .execute([path])?;
        }
        Ok(())
    }
}

impl GraphStore {
    fn rust_metadata<T: serde::de::DeserializeOwned + Default>(&self, key: &str) -> Result<T> {
        use rusqlite::OptionalExtension;
        let stored: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM index_metadata WHERE key=?1",
                [key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(stored
            .map(|v| serde_json::from_str(&v))
            .transpose()?
            .unwrap_or_default())
    }

    pub(crate) fn rust_nominals(&self) -> Result<crate::indexer::rust_receiver::Nominals> {
        self.rust_metadata("rust_nominals")
    }

    pub(crate) fn save_rust_nominals(
        &self,
        nominals: &crate::indexer::rust_receiver::Nominals,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO index_metadata(key,value) VALUES ('rust_nominals',?1)",
            [serde_json::to_string(nominals)?],
        )?;
        Ok(())
    }

    pub(crate) fn rust_library(&self) -> Result<crate::indexer::rust_receiver::Library> {
        self.rust_metadata("rust_library")
    }

    pub(crate) fn save_rust_library(
        &self,
        library: &crate::indexer::rust_receiver::Library,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO index_metadata(key,value) VALUES ('rust_library',?1)",
            [serde_json::to_string(library)?],
        )?;
        Ok(())
    }
}
