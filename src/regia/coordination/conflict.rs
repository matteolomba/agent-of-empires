//! Conflict detection over the coordination snapshot.
//!
//! The area grammar is restricted and decidable: every pattern is a sequence of
//! segments, each literal, `*` (one whole segment) or `**` only as the last
//! segment (zero or more). No partial-segment globs, `?`, character classes or
//! `**` in the middle: those are validation errors, never a silent no-conflict.
//! `ambito` is a logical identifier (case-insensitive); areas are paths and stay
//! case-sensitive.

use std::collections::BTreeSet;

use unicode_normalization::UnicodeNormalization;

use super::model::{
    AdmissionRequest, Conflict, CoordinationSnapshot, SessionRecord, AREA_TUTTO, MAX_AREE,
    MAX_CARATTERE_AREA, MODO_LETTURA, MODO_REVISIONE, MODO_SCRITTURA,
};
use crate::regia::supervisor::Istante;

/// Normalizes the logical scope identifier: NFC, trimmed, duplicate slashes
/// collapsed, trailing slash removed, lowercase.
pub fn normalizza_ambito(ambito: &str) -> Result<String, String> {
    let nfc: String = ambito.nfc().collect();
    let segmenti: Vec<&str> = nfc
        .split('/')
        .map(str::trim)
        .filter(|segmento| !segmento.is_empty())
        .collect();
    if segmenti.is_empty() {
        return Err("ambito vuoto".to_string());
    }
    if segmenti
        .iter()
        .any(|segmento| *segmento == "." || *segmento == "..")
    {
        return Err(format!("ambito con segmenti relativi: {ambito:?}"));
    }
    Ok(segmenti.join("/").to_lowercase())
}

/// Normalizes one project-relative area pattern against the restricted grammar.
pub fn normalizza_area(area: &str) -> Result<String, String> {
    let valore = area.trim();
    if valore.is_empty() {
        return Err("area vuota".to_string());
    }
    if valore.chars().count() > MAX_CARATTERE_AREA {
        return Err(format!(
            "area troppo lunga (max {MAX_CARATTERE_AREA} caratteri)"
        ));
    }
    if valore.starts_with('/')
        || valore.starts_with('~')
        || valore.starts_with('\\')
        || valore.as_bytes().get(1) == Some(&b':')
    {
        return Err(format!("area assoluta non ammessa: {valore:?}"));
    }
    let mut segmenti: Vec<&str> = Vec::new();
    for segmento in valore.split('/') {
        match segmento {
            "" | "." => continue,
            ".." => return Err(format!("area con traversal: {valore:?}")),
            altro => segmenti.push(altro),
        }
    }
    if segmenti.is_empty() {
        return Err(format!("area vuota dopo la normalizzazione: {valore:?}"));
    }
    for (posizione, segmento) in segmenti.iter().enumerate() {
        if *segmento == "*" {
            continue;
        }
        if *segmento == "**" {
            if posizione + 1 != segmenti.len() {
                return Err(format!(
                    "`**` ammesso solo come ultimo segmento: {valore:?}"
                ));
            }
            continue;
        }
        if segmento.chars().any(|c| matches!(c, '*' | '?' | '[' | ']')) {
            return Err(format!("glob non ammesso nel segmento {segmento:?}"));
        }
    }
    Ok(segmenti.join("/"))
}

/// Normalizes the request areas: at most [`MAX_AREE`], each one valid.
pub fn normalizza_aree(aree: &[String]) -> Result<Vec<String>, String> {
    if aree.len() > MAX_AREE {
        return Err(format!("troppe aree (max {MAX_AREE})"));
    }
    aree.iter().map(|area| normalizza_area(area)).collect()
}

/// `read` and `review` are the same non-claiming mode; anything else is an error.
pub fn normalizza_modo(modo: &str) -> Result<&'static str, String> {
    match modo.trim().to_lowercase().as_str() {
        MODO_SCRITTURA => Ok(MODO_SCRITTURA),
        MODO_LETTURA | MODO_REVISIONE => Ok(MODO_LETTURA),
        altro => Err(format!("modo non valido: {altro:?}")),
    }
}

/// Whether the row holds a live write claim at `adesso`.
///
/// A row without a deadline has no claim at all: an old row never blocks.
pub fn claim_attivo(record: &SessionRecord, adesso: Istante) -> bool {
    if !record.scrive() {
        return false;
    }
    Istante::from_iso(&record.claim_scadenza).is_some_and(|scadenza| adesso <= scadenza)
}

/// A write without areas claims the whole project.
pub fn aree_effettive(aree: &[String]) -> Vec<String> {
    if aree.is_empty() {
        vec![AREA_TUTTO.to_string()]
    } else {
        aree.to_vec()
    }
}

/// Whether two normalized patterns can match the same project path.
pub fn aree_si_intersecano(a: &str, b: &str) -> bool {
    let a: Vec<&str> = a.split('/').collect();
    let b: Vec<&str> = b.split('/').collect();
    interseca(&a, &b)
}

fn interseca(a: &[&str], b: &[&str]) -> bool {
    match (a.first().copied(), b.first().copied()) {
        (None, None) => true,
        // `**` is always last: it matches zero or more segments of the other side.
        (Some("**"), _) | (_, Some("**")) => true,
        (None, Some(_)) | (Some(_), None) => false,
        (Some(x), Some(y)) => (x == y || x == "*" || y == "*") && interseca(&a[1..], &b[1..]),
    }
}

/// Canonical project root: path-clean, no trailing slash (empty stays unknown).
fn progetto_canonico(percorso: &str) -> String {
    let mut parti: Vec<&str> = Vec::new();
    for segmento in percorso.trim().split('/') {
        match segmento {
            "" | "." => continue,
            ".." => {
                parti.pop();
            }
            altro => parti.push(altro),
        }
    }
    let unito = parti.join("/");
    if percorso.trim().starts_with('/') {
        format!("/{unito}")
    } else {
        unito
    }
}

/// Two project roots conflict only when equal: an unknown one (empty) counts as
/// the same project, so no real overlap is ever silently disjoint.
fn progetti_compatibili(a: &str, b: &str) -> bool {
    a.is_empty() || b.is_empty() || a == b
}

/// Conflicts of one admission request against the snapshot.
///
/// `vive` is the set of sessions the caller considers alive (fleet heartbeat or
/// the local tick observation): a claim of a dead or absent session is skipped,
/// and an expired claim never conflicts. A `read`/`review` request never
/// conflicts and never claims.
pub fn conflitti_ammissione(
    snapshot: &CoordinationSnapshot,
    richiesta: &AdmissionRequest,
    vive: &BTreeSet<String>,
    adesso: Istante,
) -> Result<Vec<Conflict>, String> {
    let ambito = normalizza_ambito(&richiesta.ambito)?;
    let modo = normalizza_modo(&richiesta.modo)?;
    let aree = normalizza_aree(&richiesta.aree)?;
    if modo != MODO_SCRITTURA {
        return Ok(Vec::new());
    }
    let nostre = aree_effettive(&aree);
    let progetto = progetto_canonico(&richiesta.project_path);
    let mut conflitti = Vec::new();
    for altra in snapshot.sessioni.values() {
        if altra.id == richiesta.session_id {
            continue;
        }
        if !vive.contains(&altra.id) || !claim_attivo(altra, adesso) {
            continue;
        }
        if !progetti_compatibili(&progetto, &progetto_canonico(&altra.project_path)) {
            continue;
        }
        let altro_ambito = normalizza_ambito(&altra.ambito).unwrap_or_default();
        let stesso_ambito = !altro_ambito.is_empty() && altro_ambito == ambito;
        let aree_altre =
            normalizza_aree(&altra.aree).unwrap_or_else(|_| vec![AREA_TUTTO.to_string()]);
        let aree_altre = aree_effettive(&aree_altre);
        let aree_sovrapposte = nostre
            .iter()
            .any(|a| aree_altre.iter().any(|b| aree_si_intersecano(a, b)));
        if !stesso_ambito && !aree_sovrapposte {
            continue;
        }
        let motivo = match (stesso_ambito, aree_sovrapposte) {
            (true, true) => "stesso ambito e aree sovrapposte",
            (true, false) => "stesso ambito",
            _ => "aree sovrapposte",
        };
        conflitti.push(Conflict {
            session_id: altra.id.clone(),
            ambito: altra.ambito.clone(),
            aree: altra.aree.clone(),
            host: String::new(),
            scadenza: altra.claim_scadenza.clone(),
            motivo: motivo.to_string(),
        });
    }
    Ok(conflitti)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADESSO: &str = "2026-01-01T00:10:00+00:00";

    fn adesso() -> Istante {
        Istante::from_iso(ADESSO).unwrap()
    }

    fn vivo(id: &str) -> BTreeSet<String> {
        BTreeSet::from([id.to_string(), "s1".to_string()])
    }

    fn riga(id: &str, ambito: &str, aree: &[&str]) -> SessionRecord {
        SessionRecord {
            id: id.to_string(),
            ambito: ambito.to_string(),
            aree: aree.iter().map(|a| a.to_string()).collect(),
            modo: MODO_SCRITTURA.to_string(),
            claim_scadenza: "2026-01-01T00:30:00+00:00".to_string(),
            project_path: "/progetti/p".to_string(),
            ..SessionRecord::default()
        }
    }

    fn richiesta(ambito: &str, aree: &[&str], modo: &str) -> AdmissionRequest {
        AdmissionRequest {
            session_id: "s1".to_string(),
            project_path: "/progetti/p".to_string(),
            change: "c".to_string(),
            ambito: ambito.to_string(),
            compito: "fetta".to_string(),
            aree: aree.iter().map(|a| a.to_string()).collect(),
            modo: modo.to_string(),
            worktree_path_atteso: "/progetti/p/wt".to_string(),
            request_key: "k1".to_string(),
        }
    }

    fn snapshot(righe: &[SessionRecord]) -> CoordinationSnapshot {
        CoordinationSnapshot {
            sessioni: righe.iter().map(|r| (r.id.clone(), r.clone())).collect(),
            righe_corrotte: 0,
        }
    }

    #[test]
    fn ambito_normalizzato_case_e_slash() {
        assert_eq!(
            normalizza_ambito("  Progetto//Change/ ").unwrap(),
            "progetto/change"
        );
        assert!(normalizza_ambito("").is_err());
        assert!(normalizza_ambito("p/../c").is_err());
        assert!(normalizza_ambito("p/./c").is_err());
    }

    #[test]
    fn area_normalizzata_path_clean() {
        assert_eq!(normalizza_area("./src//app/").unwrap(), "src/app");
        assert_eq!(normalizza_area("src/*/c").unwrap(), "src/*/c");
        assert_eq!(normalizza_area("src/**").unwrap(), "src/**");
        for male in [
            "", "/etc/x", "~/x", "../x", "a/../b", "src/*.ts", "src/a?", "src/[ab]", "src/**/c",
        ] {
            assert!(normalizza_area(male).is_err(), "doveva fallire: {male:?}");
        }
    }

    #[test]
    fn intersezione_segmento_per_segmento() {
        assert!(aree_si_intersecano("a/*/c", "a/b/*"));
        assert!(aree_si_intersecano("src/**", "src"));
        assert!(aree_si_intersecano("src/**", "src/a/b/c"));
        assert!(aree_si_intersecano("**", "qualunque/cosa"));
        assert!(!aree_si_intersecano("src/**", "docs/x"));
        assert!(!aree_si_intersecano("a/b", "a/c"));
        assert!(
            aree_si_intersecano("a/B", "a/B"),
            "path case-sensitive: uguali confliggono"
        );
        assert!(
            !aree_si_intersecano("a/B", "a/b"),
            "path case-sensitive: case diverso e' disgiunto"
        );
    }

    #[test]
    fn stesso_ambito_confligge_anche_con_aree_disgiunte() {
        let conflitti = conflitti_ammissione(
            &snapshot(&[riga("s2", "Progetto//Change", &["docs/**"])]),
            &richiesta("progetto/change", &["src/**"], MODO_SCRITTURA),
            &vivo("s2"),
            adesso(),
        )
        .unwrap();
        assert_eq!(conflitti.len(), 1);
        assert_eq!(conflitti[0].motivo, "stesso ambito");
    }

    #[test]
    fn aree_disgiunte_non_confliggono() {
        let conflitti = conflitti_ammissione(
            &snapshot(&[riga("s2", "altro/change", &["docs/**"])]),
            &richiesta("progetto/change", &["src/**"], MODO_SCRITTURA),
            &vivo("s2"),
            adesso(),
        )
        .unwrap();
        assert!(conflitti.is_empty());
    }

    #[test]
    fn pattern_contenuti_confliggono() {
        let conflitti = conflitti_ammissione(
            &snapshot(&[riga("s2", "altro/change", &["src/**"])]),
            &richiesta("progetto/change", &["src/a/*"], MODO_SCRITTURA),
            &vivo("s2"),
            adesso(),
        )
        .unwrap();
        assert_eq!(conflitti.len(), 1);
        assert_eq!(conflitti[0].motivo, "aree sovrapposte");
    }

    #[test]
    fn claim_scaduto_e_sessione_morta_non_confliggono() {
        let mut scaduta = riga("s2", "progetto/change", &[]);
        scaduta.claim_scadenza = "2026-01-01T00:05:00+00:00".to_string();
        let conflitti = conflitti_ammissione(
            &snapshot(&[scaduta.clone()]),
            &richiesta("progetto/change", &[], MODO_SCRITTURA),
            &vivo("s2"),
            adesso(),
        )
        .unwrap();
        assert!(conflitti.is_empty(), "claim scaduto non blocca");
        scaduta.claim_scadenza = "2026-01-01T00:30:00+00:00".to_string();
        let conflitti = conflitti_ammissione(
            &snapshot(&[scaduta]),
            &richiesta("progetto/change", &[], MODO_SCRITTURA),
            &BTreeSet::from(["s1".to_string()]),
            adesso(),
        )
        .unwrap();
        assert!(conflitti.is_empty(), "sessione morta non blocca");
    }

    #[test]
    fn sola_lettura_non_confligge() {
        for modo in [MODO_LETTURA, MODO_REVISIONE] {
            let conflitti = conflitti_ammissione(
                &snapshot(&[riga("s2", "progetto/change", &[])]),
                &richiesta("progetto/change", &[], modo),
                &vivo("s2"),
                adesso(),
            )
            .unwrap();
            assert!(conflitti.is_empty(), "modo {modo} non rivendica");
        }
    }

    #[test]
    fn aree_a_parita_di_progetto() {
        let mut altro_repo = riga("s2", "altro/change", &["src/**"]);
        altro_repo.project_path = "/progetti/altro".to_string();
        let conflitti = conflitti_ammissione(
            &snapshot(&[altro_repo.clone()]),
            &richiesta("progetto/change", &["src/**"], MODO_SCRITTURA),
            &vivo("s2"),
            adesso(),
        )
        .unwrap();
        assert!(
            conflitti.is_empty(),
            "progetti diversi con stesse aree relative non confliggono"
        );
        altro_repo.project_path = "/progetti/p/".to_string();
        let conflitti = conflitti_ammissione(
            &snapshot(&[altro_repo]),
            &richiesta("progetto/change", &["src/**"], MODO_SCRITTURA),
            &vivo("s2"),
            adesso(),
        )
        .unwrap();
        assert_eq!(conflitti.len(), 1, "lo slash finale non cambia il progetto");
    }

    /// A tiny glob matcher over the same restricted grammar, used only to prove
    /// the intersection has neither silent conflicts nor false disjoints.
    fn matcha(pattern: &str, percorso: &str) -> bool {
        fn ric(p: &[&str], s: &[&str]) -> bool {
            match (p.first().copied(), s.first().copied()) {
                (None, None) => true,
                (Some("**"), _) => true,
                (Some("*"), Some(_)) => ric(&p[1..], &s[1..]),
                (Some(x), Some(y)) if x == y => ric(&p[1..], &s[1..]),
                _ => false,
            }
        }
        ric(
            &pattern.split('/').collect::<Vec<_>>(),
            &percorso.split('/').collect::<Vec<_>>(),
        )
    }

    fn pattern_candidati() -> Vec<String> {
        let mut out = Vec::new();
        for lunghezza in 1..=3 {
            let mut code: Vec<Vec<&str>> = vec![vec![]];
            for _ in 0..lunghezza {
                let mut prossime = Vec::new();
                for prefisso in &code {
                    for scelta in ["a", "b", "*"] {
                        let mut nuovo = prefisso.clone();
                        nuovo.push(scelta);
                        prossime.push(nuovo);
                    }
                }
                code = prossime;
            }
            for combo in code {
                out.push(combo.join("/"));
            }
        }
        for base in out.clone() {
            out.push(format!("{base}/**"));
        }
        out
    }

    fn percorsi_candidati() -> Vec<String> {
        let mut out = Vec::new();
        for lunghezza in 1..=4 {
            let mut code: Vec<Vec<&str>> = vec![vec![]];
            for _ in 0..lunghezza {
                let mut prossime = Vec::new();
                for prefisso in &code {
                    for scelta in ["a", "b"] {
                        let mut nuovo = prefisso.clone();
                        nuovo.push(scelta);
                        prossime.push(nuovo);
                    }
                }
                code = prossime;
            }
            for combo in code {
                out.push(combo.join("/"));
            }
        }
        out
    }

    #[test]
    fn proprieta_nessun_conflitto_silenzioso_ne_falso_disgiunto() {
        let percorsi = percorsi_candidati();
        for a in pattern_candidati() {
            for b in pattern_candidati() {
                let atteso = percorsi
                    .iter()
                    .any(|percorso| matcha(&a, percorso) && matcha(&b, percorso));
                assert_eq!(
                    aree_si_intersecano(&a, &b),
                    atteso,
                    "intersezione sbagliata su {a:?} e {b:?}"
                );
            }
        }
    }
}
