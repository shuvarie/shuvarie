use super::*;

impl Store {
    pub async fn search_messages(&mut self, query: &str, limit: u64) -> Result<Vec<SearchHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let fts_query = fts_query_string(query);
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }

        // Rank the ids through the FTS index. This exact shape is what the
        // index's `fts_score`/`fts_match` pattern expects, so it is answered
        // by Tantivy (BM25) instead of the exact-token fallback — and the
        // index's ngram tokenizer makes prefix/substring queries match while
        // the user is still typing. The session join is kept out of this
        // statement: joining would defeat the pattern match and silently
        // drop back to the fallback scorer.
        let rows = toasty::sql::query(
            "SELECT id, fts_score(content, ?1) AS score \
             FROM messages \
             WHERE fts_match(content, ?1) \
             ORDER BY score DESC \
             LIMIT ?2",
        )
        .bind(&fts_query)
        .bind(limit as i64)
        .column_types([Type::I64, Type::F64])
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Search(e.to_string()))?;

        let mut ranked: Vec<(u64, f64)> = Vec::with_capacity(rows.len());
        for row in rows {
            let toasty::stmt::Value::Record(fields) = row else {
                continue;
            };
            let id = match &fields[0] {
                toasty::stmt::Value::I64(v) => *v as u64,
                toasty::stmt::Value::U64(v) => *v,
                _ => continue,
            };
            let score = match &fields[1] {
                toasty::stmt::Value::F64(v) => *v,
                toasty::stmt::Value::I64(v) => *v as f64,
                _ => 0.0,
            };
            ranked.push((id, score));
        }
        if ranked.is_empty() {
            return Ok(Vec::new());
        }

        // Resolve the ranked ids to message rows plus their session titles,
        // preserving the FTS ranking. The ids are bound positionally, never
        // interpolated into the statement.
        let mut sql = String::from(
            "SELECT m.id, m.session_id, m.seq, m.role, m.content, s.title \
             FROM messages m JOIN sessions s ON s.id = m.session_id \
             WHERE m.id IN (",
        );
        for i in 0..ranked.len() {
            if i > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&format!("?{}", i + 1));
        }
        sql.push(')');
        let mut detail = toasty::sql::query(sql).column_types([
            Type::I64,
            Type::Bytes,
            Type::I64,
            Type::String,
            Type::String,
            Type::String,
        ]);
        for (id, _) in &ranked {
            detail = detail.bind(*id as i64);
        }
        let details = detail
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Search(e.to_string()))?;

        let mut by_id: HashMap<u64, SearchHit> = HashMap::with_capacity(details.len());
        for row in details {
            let toasty::stmt::Value::Record(fields) = row else {
                continue;
            };
            let get_u64 = |i: usize| -> u64 {
                match &fields[i] {
                    toasty::stmt::Value::I64(v) => *v as u64,
                    toasty::stmt::Value::U64(v) => *v,
                    _ => 0,
                }
            };
            let get_str = |i: usize| -> String {
                match &fields[i] {
                    toasty::stmt::Value::String(s) => s.clone(),
                    _ => String::new(),
                }
            };
            let get_uuid = |i: usize| -> uuid::Uuid {
                match &fields[i] {
                    toasty::stmt::Value::Bytes(b) => uuid::Uuid::from_slice(b).unwrap_or_default(),
                    _ => uuid::Uuid::nil(),
                }
            };
            let id = get_u64(0);
            by_id.insert(
                id,
                SearchHit {
                    message_id: id,
                    session_id: get_uuid(1),
                    seq: get_u64(2),
                    role: MsgRole::from_str_loose(&get_str(3)),
                    content: get_str(4),
                    session_title: get_str(5),
                    score: 0.0,
                    source: SearchSource::Fts,
                },
            );
        }

        Ok(ranked
            .into_iter()
            .filter_map(|(id, score)| {
                by_id.remove(&id).map(|mut hit| {
                    hit.score = score;
                    hit
                })
            })
            .collect())
    }

    pub async fn upsert_embedding(
        &mut self,
        message_id: u64,
        session_id: uuid::Uuid,
        seq: u64,
        content: &str,
        vec: Vec<u8>,
    ) -> Result<()> {
        let existing = MessageEmbedding::filter_by_message_id(message_id)
            .first()
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        if let Some(emb) = existing {
            let update = MessageEmbedding::update_by_id(emb.id)
                .content(content.to_string())
                .vec(vec);
            update
                .exec(&mut self.db)
                .await
                .map_err(|e| DbError::Query(e.to_string()))?;
            return Ok(());
        }
        toasty::create!(MessageEmbedding {
            message_id,
            session_id,
            seq,
            content: content.to_string(),
            vec,
        })
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(())
    }

    pub async fn messages_missing_embeddings(
        &mut self,
        limit: u64,
    ) -> Result<Vec<EmbeddableMessage>> {
        let rows = toasty::sql::query(
            "SELECT m.id, m.session_id, m.seq, m.content \
             FROM messages m LEFT JOIN message_embeddings e ON e.message_id = m.id \
             WHERE e.id IS NULL \
             ORDER BY m.id ASC \
             LIMIT ?1",
        )
        .bind(limit as i64)
        .column_types([Type::I64, Type::Bytes, Type::I64, Type::String])
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Search(e.to_string()))?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let toasty::stmt::Value::Record(fields) = row else {
                continue;
            };
            let get_u64 = |i: usize| -> u64 {
                match &fields[i] {
                    toasty::stmt::Value::I64(v) => *v as u64,
                    toasty::stmt::Value::U64(v) => *v,
                    _ => 0,
                }
            };
            let get_uuid = |i: usize| -> uuid::Uuid {
                match &fields[i] {
                    toasty::stmt::Value::Bytes(b) => uuid::Uuid::from_slice(b).unwrap_or_default(),
                    _ => uuid::Uuid::nil(),
                }
            };
            let get_str = |i: usize| -> String {
                match &fields[i] {
                    toasty::stmt::Value::String(s) => s.clone(),
                    _ => String::new(),
                }
            };
            out.push(EmbeddableMessage {
                id: get_u64(0),
                session_id: get_uuid(1),
                seq: get_u64(2),
                content: get_str(3),
            });
        }
        Ok(out)
    }

    pub async fn semantic_search(&mut self, vec: Vec<f32>, limit: u64) -> Result<Vec<SearchHit>> {
        let vec_blob = f32_blob(&vec);
        let rows = toasty::sql::query(
            "SELECT m.id, m.session_id, m.seq, m.role, m.content, s.title, \
             vector_distance_cos(e.vec, ?1) AS d \
             FROM message_embeddings e \
             JOIN messages m ON m.id = e.message_id \
             JOIN sessions s ON s.id = m.session_id \
             ORDER BY d ASC \
             LIMIT ?2",
        )
        .bind_typed(toasty::stmt::Value::Bytes(vec_blob), db::Type::Blob)
        .bind(limit as i64)
        .column_types([
            Type::I64,
            Type::Bytes,
            Type::I64,
            Type::String,
            Type::String,
            Type::String,
            Type::F64,
        ])
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Search(e.to_string()))?;

        let mut hits = Vec::with_capacity(rows.len());
        for row in rows {
            let toasty::stmt::Value::Record(fields) = row else {
                continue;
            };
            let get_u64 = |i: usize| -> u64 {
                match &fields[i] {
                    toasty::stmt::Value::I64(v) => *v as u64,
                    toasty::stmt::Value::U64(v) => *v,
                    _ => 0,
                }
            };
            let get_str = |i: usize| -> String {
                match &fields[i] {
                    toasty::stmt::Value::String(s) => s.clone(),
                    _ => String::new(),
                }
            };
            let get_uuid = |i: usize| -> uuid::Uuid {
                match &fields[i] {
                    toasty::stmt::Value::Bytes(b) => uuid::Uuid::from_slice(b).unwrap_or_default(),
                    _ => uuid::Uuid::nil(),
                }
            };
            let get_f64 = |i: usize| -> f64 {
                match &fields[i] {
                    toasty::stmt::Value::F64(v) => *v,
                    toasty::stmt::Value::I64(v) => *v as f64,
                    _ => 0.0,
                }
            };
            hits.push(SearchHit {
                message_id: get_u64(0),
                session_id: get_uuid(1),
                seq: get_u64(2),
                role: MsgRole::from_str_loose(&get_str(3)),
                content: get_str(4),
                session_title: get_str(5),
                score: get_f64(6),
                source: SearchSource::Semantic,
            });
        }
        Ok(hits)
    }
}

/// Turn user input into a literal full-text query: every whitespace-separated
/// term becomes a quoted phrase, so characters Tantivy's query parser would
/// otherwise interpret (`-`, `+`, `:`, `*`, boolean operators, parentheses)
/// stay part of the text being searched. With the index's ngram tokenizer a
/// quoted term matches any message containing that text as a substring.
fn fts_query_string(query: &str) -> String {
    query
        .split_whitespace()
        .map(|term| {
            let escaped = term.replace('\\', "\\\\").replace('"', "\\\"");
            format!("\"{escaped}\"")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn f32_blob(values: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 4);
    for v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}
