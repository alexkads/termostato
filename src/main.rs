//! O termostato da fedora (MacBookPro11,2, i7-4770HQ).
//!
//! Um serviço só, dono de toda a parte térmica, para ninguém mexer no sistema
//! operacional: limite de potência sustentada (RAPL PL1), freio de calor,
//! piso das ventoinhas e as métricas que o Prometheus lê em `/metrics`.
//!
//! Ao parar (SIGTERM, SIGINT, crash), o PL1 fica no valor seguro: um reinício
//! nunca deixa a máquina sem limite. Os valores de fábrica só voltam com
//! `termostato --desinstalar` (ver `fabrica.rs`).
//!
//! Os superpoderes (0.5): o guardião vê os processos, aprende quem esquenta e
//! freia antes, lê a pressão de memória, segura os mal-educados no cgroup deles
//! (no modo observar, só mostra o que faria) e avisa o Grafana de tudo.
//!
//! ```text
//! termostato [config]                 # o serviço
//! termostato --desinstalar [config]   # devolve a fábrica e apaga o estado
//! sudo termostato CPU50C              # ajustes com o serviço rodando
//! sudo termostato chave=valor …       # (ver ajustes.rs)
//! termostato ajustes                  # o que está em vigor
//! sudo termostato estresse [cpu] [memoria] [disco] …  # (ver estresse.rs)
//! ```

mod ajustes;
mod avisos;
mod caixa_preta;
mod config;
mod energia;
mod estresse;
mod fabrica;
mod freio;
mod gatilhos;
mod guardiao;
mod hardware;
mod historico;
mod kernel;
mod maos;
mod metricas;
mod painel;
mod pressao;
mod processos;
mod sopro;
mod tcc;
mod vigia;

use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use avisos::{Avisador, Aviso};
use config::{Config, Ventoinhas};
use freio::{Freio, Mudanca};
use gatilhos::Alarme;
use guardiao::Guardiao;
use hardware::{Rapl, Sensor, Ventoinha};
use kernel::Kernel;
use metricas::{Retrato, VentoinhaLida};

const CONFIG_PADRAO: &str = "/etc/termostato.toml";

fn w_para_uw(w: f64) -> u64 {
    (w * 1_000_000.0).round() as u64
}

fn uw_para_w(uw: u64) -> f64 {
    uw as f64 / 1_000_000.0
}

use fabrica::{Fabrica, Piso};

struct Estado {
    retrato: Retrato,
    ultima_leitura: Option<Instant>,
    /// A config em vigor (com os ajustes) e os ajustes, para a API do painel.
    cfg: Config,
    em_vigor: toml::Table,
    historia: painel::Historia,
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "estresse") {
        if let Err(e) = estresse::principal(&args[1..]) {
            eprintln!("❌ {e}");
            std::process::exit(1);
        }
        return;
    }
    if let Some(pedido) = ajustes::interpretar(&args) {
        let caminho = std::env::var_os("TERMOSTATO_CONFIG")
            .map_or_else(|| PathBuf::from(CONFIG_PADRAO), PathBuf::from);
        if let Err(e) = pedido.and_then(|p| atender(&caminho, p)) {
            eprintln!("❌ {e}");
            std::process::exit(1);
        }
        return;
    }
    let desinstalar = args.first().is_some_and(|a| a == "--desinstalar");
    if desinstalar {
        args.remove(0);
    }
    let caminho = args
        .first()
        .map_or_else(|| PathBuf::from(CONFIG_PADRAO), PathBuf::from);
    let resultado = if desinstalar {
        devolver_a_fabrica(&caminho)
    } else {
        rodar(&caminho)
    };
    if let Err(e) = resultado {
        eprintln!("❌ {e}");
        std::process::exit(1);
    }
}

/// A primeira linha do journal: o que este termostato vai fazer.
fn anunciar(cfg: &Config, achado: &Fabrica, ventoinhas: usize) {
    let achado = achado
        .pl1_uw
        .map_or_else(|| "?".into(), |u| uw_para_w(u).to_string());
    let pl2 = if cfg.pl2_w > 0.0 {
        format!("{} W", cfg.pl2_w)
    } else {
        "o de fábrica".into()
    };
    let modo = match cfg.ventoinhas {
        Ventoinhas::Maximo => "no máximo",
        Ventoinhas::Curva => "pela curva",
        Ventoinhas::Automatico => "automático",
    };
    println!(
        "🌡️ termostato {} · limite normal PL1 {} W (achado {achado} W) · PL2 {pl2} · curva de freio: {} °C → {} W até {} °C → {} W, previsão de {} s sobre {} leituras, solta a {} W/s · ventoinhas: {modo} ({ventoinhas}) · métricas em http://{}/metrics",
        env!("CARGO_PKG_VERSION"),
        cfg.pl1_normal_w,
        cfg.freio_comeca_c,
        cfg.pl1_normal_w,
        cfg.freio_acima_c,
        cfg.pl1_freio_w,
        cfg.previsao_s,
        cfg.janela_leituras,
        cfg.subida_w_por_s,
        cfg.escuta,
    );
}

// A subida e o laço em sequência: dividir espalharia a ordem que importa
// (fábrica, sinais, HTTP, guardião, laço, parada segura).
#[allow(clippy::too_many_lines)]
fn rodar(caminho: &Path) -> Result<(), String> {
    let base = Config::ler(caminho)?;
    let estado_dir = PathBuf::from(&base.estado);
    let mut ajustes_lidos = ajustes::texto(&estado_dir);
    let mut ajustes_em_vigor = toml::Table::new();
    let mut cfg = match ajustes::tabela(&ajustes_lidos)
        .and_then(|t| ajustes::config_com(caminho, &t).map(|c| (t, c)))
    {
        Ok((t, c)) => {
            for (k, v) in ajustes::achatar(&t) {
                println!("🎛️ ajuste em vigor: {k} = {v}");
            }
            ajustes_em_vigor = t;
            c
        }
        Err(e) => {
            eprintln!("⚠️ ajustes ignorados: {e}");
            base.clone()
        }
    };
    let inicial = cfg.clone();
    let sysfs = PathBuf::from(&cfg.sysfs);
    let sensor = esperar_o_sensor(&sysfs)?;
    let mut rapl = match Rapl::achar(&sysfs) {
        Ok(r) => Some(r),
        Err(e) => {
            eprintln!("⚠️ {e}: sigo sem limite de potência, só medindo");
            None
        }
    };
    // Subindo cedo no boot, o `applesmc` pode ainda não ter carregado: o laço
    // procura as ventoinhas de novo enquanto não as encontrar.
    let mut ventoinhas = hardware::ventoinhas(&sysfs);

    let achado = Fabrica {
        pl1_uw: rapl.as_ref().and_then(|r| r.pl1_uw().ok()),
        pisos: ventoinhas
            .iter()
            .filter_map(|v| {
                v.piso().ok().map(|rpm| Piso {
                    ventoinha: v.numero.clone(),
                    rpm,
                })
            })
            .collect(),
        tcc_offset_c: None,
        pl2_uw: rapl.as_ref().and_then(|r| r.pl2_uw().ok()),
    };
    anunciar(&cfg, &achado, ventoinhas.len());
    match fabrica::guardar_se_faltar(Path::new(&cfg.estado), &achado) {
        Ok(true) => println!(
            "💾 valores de fábrica guardados em {} (só o --desinstalar os devolve)",
            fabrica::arquivo(Path::new(&cfg.estado)).display()
        ),
        Ok(false) => {}
        Err(e) => eprintln!("⚠️ não guardei os valores de fábrica: {e}"),
    }
    let pl2_fabrica_uw = pl2_de_fabrica(Path::new(&cfg.estado), achado.pl2_uw);

    let parar = Arc::new(AtomicBool::new(false));
    for sinal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::flag::register(sinal, Arc::clone(&parar))
            .map_err(|e| format!("sinal {sinal}: {e}"))?;
    }

    let estado = Arc::new(Mutex::new(Estado {
        retrato: Retrato::default(),
        ultima_leitura: None,
        cfg: cfg.clone(),
        em_vigor: ajustes_em_vigor.clone(),
        historia: painel::Historia::default(),
    }));
    let ouvinte = TcpListener::bind(&cfg.escuta)
        .map_err(|e| format!("não escutei em {}: {e}", cfg.escuta))?;
    {
        let estado = Arc::clone(&estado);
        let validade = Duration::from_secs_f64(cfg.intervalo_s * 3.0);
        let caminho = caminho.to_path_buf();
        std::thread::spawn(move || servir(&ouvinte, &estado, validade, &caminho));
    }

    let (avisador, sem_grafana) = Avisador::novo(&cfg.grafana);
    if let Some(motivo) = sem_grafana {
        eprintln!("⚠️ {motivo}");
    }
    let (mut kernel, tcc_de_antes) = Kernel::novo(&cfg, &avisador);
    // O TCC offset de fábrica entra no arquivo só se ele ainda não existia.
    if tcc_de_antes.is_some() {
        let estado_dir = Path::new(&cfg.estado);
        if let Ok(Some(mut f)) = fabrica::ler(estado_dir)
            && f.tcc_offset_c.is_none()
        {
            f.tcc_offset_c = Some(0);
            let _ = fabrica::regravar(estado_dir, &f);
        }
    }
    let boot = vigia::boot_id(Path::new(&cfg.proc));
    contar_a_queda(&cfg, &boot, &avisador);
    let mut caixa = match caixa_preta::CaixaPreta::abrir(
        Path::new(&cfg.estado),
        cfg.caixa_preta.horas,
        cfg.caixa_preta.mb_max,
    ) {
        Ok(c) => {
            println!(
                "📼 caixa-preta em {}/caixa-preta: {} h, até {} MB",
                cfg.estado, cfg.caixa_preta.horas, cfg.caixa_preta.mb_max
            );
            Some(c)
        }
        Err(e) => {
            eprintln!("⚠️ caixa-preta: {e}: sigo sem ela");
            None
        }
    };
    let mut guardiao = Guardiao::novo(&cfg, avisador);
    guardiao.avisador().avisar(Aviso::novo(
        format!(
            "🌡️ termostato {} subiu (mãos: {:?})",
            env!("CARGO_PKG_VERSION"),
            cfg.maos.modo
        ),
        &["subiu"],
    ));

    let mut freio = Freio::default();
    let mut sopros: Vec<sopro::Sopro> = Vec::new();
    let mut retrato = Retrato::default();
    let mut anterior = Instant::now();
    let inicio = anterior;

    while !parar.load(Ordering::Relaxed) {
        let agora = Instant::now();
        let dt = agora.duration_since(anterior).as_secs_f64();
        anterior = agora;
        retrato.leituras += 1;

        let agora_s = agora.duration_since(inicio).as_secs_f64();
        let texto = ajustes::texto(&estado_dir);
        if texto != ajustes_lidos {
            ajustes_lidos = texto;
            recarregar(
                caminho,
                &ajustes_lidos,
                &inicial,
                &mut ajustes_em_vigor,
                &mut cfg,
                &mut guardiao,
                &mut retrato,
            );
        }
        retrato.alvo_c = cfg.alvo_c;
        retrato.ajustes = ajustes::achatar(&ajustes_em_vigor).len();
        match sensor.celsius() {
            Ok(t) => {
                let prevista_processos = guardiao.antes_do_freio(agora_s, t, &cfg);
                let d = freio.ler(agora_s, t, prevista_processos, &cfg);
                registrar_o_freio(t, &d, &cfg, &mut retrato, guardiao.avisador());
                guardiao.depois_do_freio(agora_s, t, &d, &cfg, &mut retrato);
            }
            Err(e) => {
                retrato.falhas_de_leitura += 1;
                retrato.temperatura_c = None;
                eprintln!("⚠️ temperatura: {e}");
            }
        }
        if freio.acionado() {
            retrato.segundos_acionado += dt;
        }
        retrato.freio_acionado = freio.acionado();
        retrato.pl1_alvo_w = freio.pl1_w(&cfg);

        if let (Some(r), Some(alvo)) = (rapl.as_ref(), alvo_do_pl2(&cfg, pl2_fabrica_uw)) {
            cuidar_do_pl2(r, alvo, &mut retrato, guardiao.avisador());
        }
        if let Some(r) = rapl.as_mut() {
            cuidar_do_rapl(
                r,
                w_para_uw(retrato.pl1_alvo_w),
                &mut retrato,
                guardiao.avisador(),
            );
        }
        if cfg.ventoinhas != Ventoinhas::Automatico {
            if ventoinhas.is_empty() {
                ventoinhas = hardware::ventoinhas(&sysfs);
                if !ventoinhas.is_empty() {
                    println!(
                        "🌀 {} ventoinhas apareceram (applesmc carregou)",
                        ventoinhas.len()
                    );
                }
            }
            if cfg.ventoinhas == Ventoinhas::Maximo {
                for v in &ventoinhas {
                    cuidar_da_ventoinha(v, &mut retrato);
                }
            } else {
                sopros.resize_with(ventoinhas.len(), sopro::Sopro::default);
                // Sem leitura de temperatura, a curva não sabe: sopra tudo.
                let t = retrato.temperatura_c.unwrap_or(f64::INFINITY);
                for (v, s) in ventoinhas.iter().zip(sopros.iter_mut()) {
                    soprar_pela_curva(v, s, t, dt, &cfg, &mut retrato);
                }
            }
        }
        retrato.ventoinhas = ventoinhas
            .iter()
            .map(|v| VentoinhaLida {
                numero: v.numero.clone(),
                rpm: v.rpm().ok(),
                piso: v.piso().ok(),
                maximo: v.maximo().ok(),
            })
            .collect();
        retrato.frequencia_mhz = hardware::frequencia_mhz(&sysfs);
        kernel.a_cada_volta(agora_s, guardiao.avisador(), &mut retrato);
        if let Some(c) = caixa.as_mut() {
            let t = agora_unix();
            if let Err(e) = c.gravar(t, &caixa_preta::linha(&retrato, t, &boot)) {
                eprintln!("⚠️ {e}");
            }
        }

        if let Ok(mut e) = estado.lock() {
            e.retrato = retrato.clone();
            e.ultima_leitura = Some(Instant::now());
            e.cfg = cfg.clone();
            e.em_vigor = ajustes_em_vigor.clone();
            e.historia.registrar(agora_unix(), dt, &retrato);
        }
        esperar(
            Duration::from_secs_f64(cfg.intervalo_s),
            &parar,
            kernel.alarme(),
        );
    }

    guardiao.parar();
    parar_seguro(rapl.as_ref(), &cfg);
    if let Some(c) = caixa.as_mut() {
        c.sincronizar();
    }
    caixa_preta::marcar_parada_limpa(Path::new(&cfg.estado));
    Ok(())
}

/// Na subida: se a parada anterior não foi limpa, conta o que a caixa-preta
/// viu por último.
fn contar_a_queda(cfg: &Config, boot: &str, avisador: &Avisador) {
    let estado = Path::new(&cfg.estado);
    let Some(q) = caixa_preta::verificar_queda(estado, boot) else {
        return;
    };
    let fuso = std::fs::read("/etc/localtime").map_or(0, |b| caixa_preta::fuso_s(&b));
    let texto = caixa_preta::descrever(&q, fuso);
    println!("{texto}");
    match caixa_preta::guardar_queda(estado, &q, &texto) {
        Ok(p) => println!("📼 o último minuto antes da queda está em {}", p.display()),
        Err(e) => eprintln!("⚠️ {e}"),
    }
    avisador.avisar(Aviso::novo(texto, &["queda"]));
}

/// O arquivo de ajustes mudou: confere, troca a config e avisa o que mudou.
/// Ajuste inválido (alguém editou à mão) fica de fora, e vale o de antes.
fn recarregar(
    caminho: &Path,
    texto: &str,
    inicial: &Config,
    em_vigor: &mut toml::Table,
    cfg: &mut Config,
    guardiao: &mut Guardiao,
    retrato: &mut Retrato,
) {
    let lido =
        ajustes::tabela(texto).and_then(|t| ajustes::config_com(caminho, &t).map(|c| (t, c)));
    let (tabela, mut nova) = match lido {
        Ok(par) => par,
        Err(e) => {
            let texto = format!("⚠️ ajustes recusados, sigo com os de antes: {e}");
            eprintln!("{texto}");
            retrato.contar("ajuste_recusado");
            guardiao
                .avisador()
                .avisar(Aviso::novo(texto, &["ajuste", "recusado"]));
            return;
        }
    };
    for campo in ajustes::manter_os_da_subida(inicial, &mut nova) {
        eprintln!("⚠️ {campo} só muda reiniciando o serviço: ignorado");
    }
    let mudou = ajustes::diferencas(em_vigor, &tabela);
    if cfg.maos.modo == config::Modo::Agir && nova.maos.modo != config::Modo::Agir {
        guardiao.soltar_as_maos();
    }
    *cfg = nova;
    *em_vigor = tabela;
    if mudou.is_empty() {
        return;
    }
    retrato.contar("ajuste");
    let texto = format!("🎛️ ajuste: {}", mudou.join(", "));
    println!("{texto}");
    guardiao.avisador().avisar(Aviso::novo(texto, &["ajuste"]));
}

/// `termostato CPU50C`, `chave=valor`, `ajustes`, `padrao`: grava o pedido no
/// estado, para o serviço aplicar na próxima volta.
fn atender(caminho: &Path, pedido: ajustes::Pedido) -> Result<(), String> {
    let base = Config::ler(caminho)?;
    let estado = PathBuf::from(&base.estado);
    let atual = ajustes::tabela(&ajustes::texto(&estado))?;
    let novo = match pedido {
        ajustes::Pedido::Mostrar => {
            let cfg = ajustes::config_com(caminho, &atual)?;
            let lista = ajustes::achatar(&atual);
            if lista.is_empty() {
                println!("sem ajustes: vale só {}", caminho.display());
            }
            for (k, v) in lista {
                println!("🎛️ {k} = {v}");
            }
            if cfg.alvo_c > 0.0 {
                println!(
                    "🎯 alvo: CPU em {} °C (PL1 entre {} e {} W)",
                    cfg.alvo_c, cfg.pl1_minimo_w, cfg.pl1_normal_w
                );
            } else {
                println!(
                    "🎯 sem alvo: só a curva ({} °C → {} °C)",
                    cfg.freio_comeca_c, cfg.freio_acima_c
                );
            }
            return Ok(());
        }
        ajustes::Pedido::Limpar => toml::Table::new(),
        ajustes::Pedido::Ajustar(pares) => {
            let mut t = atual.clone();
            for (k, v) in pares {
                ajustes::aplicar(&mut t, &k, v);
            }
            t
        }
    };
    let cfg = ajustes::config_com(caminho, &novo)?;
    ajustes::gravar(&estado, &novo)?;
    let mudou = ajustes::diferencas(&atual, &novo);
    if mudou.is_empty() {
        println!("nada mudou");
    }
    for linha in &mudou {
        println!("🎛️ {linha}");
    }
    if cfg.alvo_c > 0.0 {
        println!("🎯 alvo: CPU em {} °C", cfg.alvo_c);
    }
    println!(
        "✅ gravado em {}: o serviço aplica em até {} s",
        ajustes::arquivo(&estado).display(),
        cfg.intervalo_s
    );
    Ok(())
}

/// Subindo cedo no boot, o `coretemp` pode ainda não ter carregado: espera
/// até 30 s por ele antes de desistir (e o systemd tenta de novo em 3 s).
fn esperar_o_sensor(sysfs: &Path) -> Result<Sensor, String> {
    let mut ultimo = String::new();
    for tentativa in 0..30 {
        match Sensor::achar(sysfs) {
            Ok(s) => {
                if tentativa > 0 {
                    println!("🌡️ sensor encontrado depois de {tentativa} s");
                }
                return Ok(s);
            }
            Err(e) => ultimo = e,
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    Err(ultimo)
}

/// O que a curva decidiu: retrato, journal e Grafana.
fn registrar_o_freio(
    t: f64,
    d: &freio::Decisao,
    cfg: &Config,
    retrato: &mut Retrato,
    avisador: &Avisador,
) {
    retrato.temperatura_c = Some(t);
    retrato.temperatura_prevista_c = Some(d.prevista_c);
    retrato.tendencia_c_s = Some(d.tendencia_c_s);
    retrato.freio_intensidade = d.intensidade;
    retrato.decisao = metricas::DecisaoLida {
        pela_curva_w: d.pela_curva_w,
        do_alvo_w: d.do_alvo_w,
        prevista_processos_c: d.prevista_processos_c,
        antecipado: d.antecipado,
        pelo_alvo: d.pelo_alvo,
    };
    let texto = match d.mudanca {
        Some(Mudanca::Acionou) if d.pelo_alvo => {
            retrato.acionamentos += 1;
            retrato.contar("freio_acionado");
            format!(
                "🎯 {t:.0} °C, acima do alvo de {} °C: freio acionado, PL1 em {:.1} W",
                cfg.alvo_c, d.pl1_w
            )
        }
        Some(Mudanca::Acionou) => {
            retrato.acionamentos += 1;
            retrato.contar("freio_acionado");
            format!(
                "🔥 {t:.0} °C agora, {:.0} °C previstos em {} s ({:+.1} °C/s): freio de calor acionado, PL1 em {:.1} W",
                d.prevista_c, cfg.previsao_s, d.tendencia_c_s, d.pl1_w
            )
        }
        Some(Mudanca::Desligou) => {
            retrato.contar("freio_desligado");
            format!(
                "❄️ {t:.0} °C: freio de calor desligado, de volta ao limite normal de {} W",
                cfg.pl1_normal_w
            )
        }
        None => return,
    };
    println!("{texto}");
    let tag = if d.mudanca == Some(Mudanca::Acionou) {
        "acionado"
    } else {
        "desligado"
    };
    avisador.avisar(Aviso::novo(texto, &["freio", tag]));
}

/// Grava o PL1 quando ele não é o alvo: na subida, a cada mudança do freio, e
/// quando outro programa (o `tuned`, um script) o mudou por fora.
fn cuidar_do_rapl(r: &mut Rapl, alvo_uw: u64, retrato: &mut Retrato, avisador: &Avisador) {
    match r.pl1_uw() {
        Ok(atual) if atual.abs_diff(alvo_uw) > 500_000 => {
            if let Err(e) = r.definir_pl1_uw(alvo_uw) {
                retrato.falhas_de_leitura += 1;
                eprintln!("⚠️ PL1: {e}");
            } else if retrato
                .pl1_w
                .is_some_and(|antes| w_para_uw(antes).abs_diff(atual) < 500_000)
            {
                // O PL1 lido na volta anterior era o nosso: quem mudou foi o freio.
            } else {
                let texto = format!(
                    "🔧 PL1 estava em {} W: reaplicado {} W (outro programa mexeu)",
                    uw_para_w(atual),
                    uw_para_w(alvo_uw)
                );
                println!("{texto}");
                retrato.contar("pl1_reaplicado");
                avisador.avisar(Aviso::novo(texto, &["pl1"]));
            }
        }
        Ok(_) => {}
        Err(e) => {
            retrato.falhas_de_leitura += 1;
            eprintln!("⚠️ PL1: {e}");
        }
    }
    retrato.pl1_w = r.pl1_uw().ok().map(uw_para_w);
    retrato.pl2_w = r.pl2_uw().ok().map(uw_para_w);
    match r.potencia_w() {
        Ok(p) => retrato.potencia_w = p.or(retrato.potencia_w),
        Err(e) => {
            retrato.falhas_de_leitura += 1;
            eprintln!("⚠️ potência: {e}");
        }
    }
}

/// O PL2 de fábrica. Um `fabrica.toml` de antes da 0.9 não o tem: acrescenta
/// o lido agora, que ainda é o de fábrica, porque nenhuma versão anterior
/// gravava o PL2.
fn pl2_de_fabrica(estado: &Path, lido_uw: Option<u64>) -> Option<u64> {
    match fabrica::ler(estado) {
        Ok(Some(f)) if f.pl2_uw.is_some() => f.pl2_uw,
        Ok(Some(mut f)) => {
            f.pl2_uw = lido_uw;
            if let Err(e) = fabrica::regravar(estado, &f) {
                eprintln!("⚠️ não guardei o PL2 de fábrica: {e}");
            }
            lido_uw
        }
        _ => lido_uw,
    }
}

/// O PL2 que o termostato quer: o `pl2_w`, ou o de fábrica com `pl2_w = 0`.
/// Assim, tirar o ajuste (`pl2_w=padrao`) devolve o turbo de fábrica.
fn alvo_do_pl2(cfg: &Config, fabrica_uw: Option<u64>) -> Option<u64> {
    if cfg.pl2_w > 0.0 {
        Some(w_para_uw(cfg.pl2_w))
    } else {
        fabrica_uw
    }
}

/// Grava o PL2 quando ele não é o alvo: na subida, quando o `pl2_w` muda e
/// quando outro programa o mudou por fora. O freio não mexe no PL2.
fn cuidar_do_pl2(r: &Rapl, alvo_uw: u64, retrato: &mut Retrato, avisador: &Avisador) {
    let atual = match r.pl2_uw() {
        Ok(a) => a,
        Err(e) => {
            retrato.falhas_de_leitura += 1;
            eprintln!("⚠️ PL2: {e}");
            return;
        }
    };
    if atual.abs_diff(alvo_uw) <= 500_000 {
        return;
    }
    if let Err(e) = r.definir_pl2_uw(alvo_uw) {
        retrato.falhas_de_leitura += 1;
        eprintln!("⚠️ PL2: {e}");
        return;
    }
    let mudou_por_fora = retrato
        .pl2_w
        .is_some_and(|antes| w_para_uw(antes).abs_diff(atual) > 500_000);
    if mudou_por_fora {
        let texto = format!(
            "🔧 PL2 estava em {} W: reaplicado {} W (outro programa mexeu)",
            uw_para_w(atual),
            uw_para_w(alvo_uw)
        );
        println!("{texto}");
        retrato.contar("pl2_reaplicado");
        avisador.avisar(Aviso::novo(texto, &["pl2"]));
    } else {
        println!(
            "⚡ PL2 {} → {} W (turbo curto)",
            uw_para_w(atual),
            uw_para_w(alvo_uw)
        );
    }
    retrato.pl2_w = Some(uw_para_w(alvo_uw));
}

fn cuidar_da_ventoinha(v: &Ventoinha, retrato: &mut Retrato) {
    match (v.piso(), v.maximo()) {
        (Ok(piso), Ok(max)) if piso != max => match v.definir_piso(max) {
            Ok(()) => println!("🌀 ventoinha {}: piso {piso} → {max} RPM", v.numero),
            Err(e) => {
                retrato.falhas_de_leitura += 1;
                eprintln!("⚠️ ventoinha {}: {e}", v.numero);
            }
        },
        (Ok(_), Ok(_)) => {}
        (Err(e), _) | (_, Err(e)) => {
            retrato.falhas_de_leitura += 1;
            eprintln!("⚠️ ventoinha {}: {e}", v.numero);
        }
    }
}

/// Modo curva: grava o piso que a curva pede, se mudou de degrau. O journal
/// só registra quando a ventoinha chega ao mínimo ou ao máximo; o resto do
/// caminho fica nas métricas (`termostato_ventoinha_rpm{medida="piso"}`).
fn soprar_pela_curva(
    v: &Ventoinha,
    s: &mut sopro::Sopro,
    t: f64,
    dt: f64,
    cfg: &Config,
    retrato: &mut Retrato,
) {
    let (piso, max) = match (v.piso(), v.maximo()) {
        (Ok(p), Ok(m)) => (p, m),
        (Err(e), _) | (_, Err(e)) => {
            retrato.falhas_de_leitura += 1;
            eprintln!("⚠️ ventoinha {}: {e}", v.numero);
            return;
        }
    };
    let minimo = cfg.ventoinhas_minimo_rpm.min(max);
    let novo = s.decidir(t, dt, minimo, max, cfg);
    let media = s.suavizada().unwrap_or(t);
    if novo == piso {
        return;
    }
    match v.definir_piso(novo) {
        Ok(()) if novo == max => {
            println!(
                "🌀 ventoinha {}: piso {piso} → {novo} RPM (máximo, média de {media:.0} °C)",
                v.numero
            );
        }
        Ok(()) if novo == minimo => {
            println!(
                "🌀 ventoinha {}: piso {piso} → {novo} RPM (mínimo, média de {media:.0} °C)",
                v.numero
            );
        }
        Ok(()) => {}
        Err(e) => {
            retrato.falhas_de_leitura += 1;
            eprintln!("⚠️ ventoinha {}: {e}", v.numero);
        }
    }
}

/// Dorme o intervalo em fatias curtas, para o SIGTERM não esperar a volta toda.
fn esperar(intervalo: Duration, parar: &AtomicBool, alarme: Option<&Alarme>) {
    let fim = Instant::now() + intervalo;
    while !parar.load(Ordering::Relaxed) {
        // O kernel avisou que a memória apertou: a próxima volta é agora.
        if alarme.is_some_and(|a| a.tocou.load(Ordering::Relaxed)) {
            break;
        }
        let falta = fim.saturating_duration_since(Instant::now());
        if falta.is_zero() {
            break;
        }
        std::thread::sleep(falta.min(Duration::from_millis(100)));
    }
}

/// Ao parar: o PL1 vai ao valor seguro (se o freio estava acionado, sai dos
/// 25 W) e as ventoinhas ficam como estão. Nada volta à fábrica aqui.
fn parar_seguro(rapl: Option<&Rapl>, cfg: &Config) {
    if let Some(r) = rapl
        && let Err(e) = r.definir_pl1_uw(w_para_uw(cfg.pl1_normal_w))
    {
        eprintln!("⚠️ PL1 ao parar: {e}");
    }
    println!(
        "👋 termostato parado com o PL1 em {} W (a fábrica só volta com --desinstalar)",
        cfg.pl1_normal_w
    );
}

/// `--desinstalar`: devolve o PL1 e os pisos guardados na primeira subida e
/// apaga o estado. Sem estado, não há o que devolver, e o hardware fica.
fn devolver_a_fabrica(caminho: &Path) -> Result<(), String> {
    let cfg = Config::ler(caminho)?;
    let estado = PathBuf::from(&cfg.estado);
    let Some(f) = fabrica::ler(&estado)? else {
        println!("sem valores de fábrica guardados: nada a devolver");
        return Ok(());
    };
    devolver(&cfg, &f)?;
    ajustes::apagar(&estado)?;
    fabrica::apagar(&estado)
}

fn devolver(cfg: &Config, f: &Fabrica) -> Result<(), String> {
    let sysfs = &PathBuf::from(&cfg.sysfs);
    if let Some(o) = f.tcc_offset_c {
        match tcc::Msr::achar(Path::new(&cfg.dev_cpu)).and_then(|m| m.definir_offset(o)) {
            Ok(tjmax) => println!(
                "↩️ TCC offset devolvido a {o} °C: o chip volta a se frear só a {} °C",
                tjmax.saturating_sub(o)
            ),
            Err(e) => eprintln!("⚠️ não devolvi o TCC offset: {e} (ele volta a 0 no próximo boot)"),
        }
    }
    if let Some(uw) = f.pl1_uw {
        Rapl::achar(sysfs)?.definir_pl1_uw(uw)?;
        println!("↩️ PL1 devolvido a {} W", uw_para_w(uw));
    }
    if let Some(uw) = f.pl2_uw {
        Rapl::achar(sysfs)?.definir_pl2_uw(uw)?;
        println!("↩️ PL2 devolvido a {} W", uw_para_w(uw));
    }
    let ventoinhas = hardware::ventoinhas(sysfs);
    for p in &f.pisos {
        if let Some(v) = ventoinhas.iter().find(|v| v.numero == p.ventoinha) {
            v.definir_piso(p.rpm)?;
            println!("↩️ ventoinha {}: piso devolvido a {} RPM", v.numero, p.rpm);
        }
    }
    Ok(())
}

fn agora_unix() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Uma thread por conexão: o painel baixando o wasm não atrasa o Prometheus.
fn servir(ouvinte: &TcpListener, estado: &Arc<Mutex<Estado>>, validade: Duration, caminho: &Path) {
    let fuso = painel::fuso_local_s();
    for conexao in ouvinte.incoming().flatten() {
        let estado = Arc::clone(estado);
        let caminho = caminho.to_path_buf();
        std::thread::spawn(move || {
            let _ = responder(conexao, &estado, validade, &caminho, fuso);
        });
    }
}

fn responder(
    mut conexao: TcpStream,
    estado: &Mutex<Estado>,
    validade: Duration,
    caminho_config: &Path,
    fuso: i64,
) -> std::io::Result<()> {
    conexao.set_read_timeout(Some(Duration::from_secs(5)))?;
    // Lê o pedido inteiro: responder no primeiro pedaço e fechar com o resto
    // por ler faz o kernel mandar RST, e o cliente vê "connection reset".
    let pedido = painel::ler_pedido(&mut conexao)?;
    let (status, tipo, corpo): painel::Resposta = {
        let e = estado
            .lock()
            .map_err(|_| std::io::Error::other("estado envenenado"))?;
        let fresca = e.ultima_leitura.is_some_and(|t| t.elapsed() <= validade);
        match (pedido.metodo.as_str(), pedido.caminho.as_str()) {
            ("GET", "/metrics") => (
                "200 OK",
                "text/plain; version=0.0.4; charset=utf-8",
                e.retrato.em_texto().into_bytes(),
            ),
            ("GET", "/saude") if fresca => {
                ("200 OK", "text/plain; charset=utf-8", b"ok\n".to_vec())
            }
            ("GET", "/saude") => (
                "503 Service Unavailable",
                "text/plain; charset=utf-8",
                b"sem leitura recente\n".to_vec(),
            ),
            ("GET", "/api/estado") => (
                "200 OK",
                "application/json",
                painel::estado_json(
                    &e.retrato,
                    &e.historia,
                    &e.cfg,
                    &e.em_vigor,
                    agora_unix(),
                    fuso,
                    painel::autorizar(&pedido, &e.cfg).is_ok(),
                )
                .into_bytes(),
            ),
            ("POST", "/api/ajustes") => {
                let cfg = e.cfg.clone();
                drop(e);
                painel::ajustar(&pedido, &cfg, caminho_config)
            }
            ("GET", c) => painel::ARQUIVOS
                .iter()
                .find(|(p, _, _)| *p == c || (c == "/index.html" && *p == "/"))
                .map_or_else(
                    || {
                        (
                            "404 Not Found",
                            "text/plain; charset=utf-8",
                            b"use /, /api/estado, /metrics ou /saude\n".to_vec(),
                        )
                    },
                    |(_, t, b)| ("200 OK", *t, b.to_vec()),
                ),
            _ => (
                "405 Method Not Allowed",
                "text/plain; charset=utf-8",
                b"metodo nao aceito\n".to_vec(),
            ),
        }
    };
    write!(
        conexao,
        "HTTP/1.1 {status}\r\nContent-Type: {tipo}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        corpo.len()
    )?;
    conexao.write_all(&corpo)
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn watts_e_microwatts() {
        assert_eq!(w_para_uw(38.0), 38_000_000);
        assert!((uw_para_w(25_000_000) - 25.0).abs() < f64::EPSILON);
    }

    #[test]
    fn reaplica_o_pl1_mudado_por_fora_e_mede() {
        let d = tempfile::tempdir().unwrap();
        hardware::sysfs_de_teste::montar(d.path(), 70);
        let mut r = Rapl::achar(d.path()).unwrap();
        let mut retrato = Retrato::default();
        cuidar_do_rapl(&mut r, w_para_uw(38.0), &mut retrato, &Avisador::mudo());
        assert_eq!(r.pl1_uw().unwrap(), 38_000_000);
        assert_eq!(retrato.pl1_w, Some(38.0));
        assert_eq!(retrato.pl2_w, Some(125.0));
        // Alguém (o tuned) volta o PL1 a 100 W: a próxima volta corrige.
        r.definir_pl1_uw(100_000_000).unwrap();
        cuidar_do_rapl(&mut r, w_para_uw(38.0), &mut retrato, &Avisador::mudo());
        assert_eq!(r.pl1_uw().unwrap(), 38_000_000);
        assert_eq!(retrato.falhas_de_leitura, 0);
    }

    #[test]
    fn mantem_o_pl2_e_devolve_o_de_fabrica_sem_ajuste() {
        let d = tempfile::tempdir().unwrap();
        hardware::sysfs_de_teste::montar(d.path(), 70);
        let r = Rapl::achar(d.path()).unwrap();
        let mut retrato = Retrato::default();
        let fabrica = Some(125_000_000);
        let com = |pl2_w| Config {
            pl2_w,
            ..Config::default()
        };
        // pl2_w = 40: grava na subida.
        let alvo = alvo_do_pl2(&com(40.0), fabrica).unwrap();
        cuidar_do_pl2(&r, alvo, &mut retrato, &Avisador::mudo());
        assert_eq!(r.pl2_uw().unwrap(), 40_000_000);
        assert_eq!(retrato.acoes.get("pl2_reaplicado"), None, "foi o ajuste");
        // Outro programa volta o PL2 a 125 W: a próxima volta corrige e conta.
        r.definir_pl2_uw(125_000_000).unwrap();
        cuidar_do_pl2(&r, alvo, &mut retrato, &Avisador::mudo());
        assert_eq!(r.pl2_uw().unwrap(), 40_000_000);
        assert_eq!(retrato.acoes.get("pl2_reaplicado"), Some(&1));
        // pl2_w=padrao (0): o turbo volta ao de fábrica.
        let alvo = alvo_do_pl2(&com(0.0), fabrica).unwrap();
        cuidar_do_pl2(&r, alvo, &mut retrato, &Avisador::mudo());
        assert_eq!(r.pl2_uw().unwrap(), 125_000_000);
        assert_eq!(retrato.acoes.get("pl2_reaplicado"), Some(&1));
        // Sem fábrica conhecida e sem ajuste, não há alvo: ninguém mexe.
        assert_eq!(alvo_do_pl2(&com(0.0), None), None);
        assert_eq!(retrato.falhas_de_leitura, 0);
    }

    #[test]
    fn fabrica_antiga_ganha_o_pl2_lido_e_a_nova_fica() {
        let est = tempfile::tempdir().unwrap();
        // Sem fabrica.toml (nem RAPL guardado): vale o lido, e nada é gravado.
        assert_eq!(pl2_de_fabrica(est.path(), Some(1)), Some(1));
        assert_eq!(fabrica::ler(est.path()).unwrap(), None);
        // O fabrica.toml de antes da 0.9: ganha o PL2 lido.
        std::fs::write(fabrica::arquivo(est.path()), "pl1_uw = 100000000\n").unwrap();
        assert_eq!(
            pl2_de_fabrica(est.path(), Some(125_000_000)),
            Some(125_000_000)
        );
        let f = fabrica::ler(est.path()).unwrap().unwrap();
        assert_eq!(f.pl2_uw, Some(125_000_000));
        assert_eq!(f.pl1_uw, Some(100_000_000));
        // Depois disso, o PL2 lido (já o do termostato) não substitui o guardado.
        assert_eq!(
            pl2_de_fabrica(est.path(), Some(40_000_000)),
            Some(125_000_000)
        );
    }

    #[test]
    fn parar_deixa_o_valor_seguro_e_nao_a_fabrica() {
        let d = tempfile::tempdir().unwrap();
        hardware::sysfs_de_teste::montar(d.path(), 95);
        let r = Rapl::achar(d.path()).unwrap();
        // O freio estava acionado (25 W) quando o SIGTERM chegou.
        r.definir_pl1_uw(25_000_000).unwrap();
        parar_seguro(Some(&r), &Config::default());
        assert_eq!(
            r.pl1_uw().unwrap(),
            38_000_000,
            "nem 25 W nem os 100 W de fábrica"
        );
    }

    #[test]
    fn curva_baixa_o_piso_com_a_cpu_fria_e_sobe_com_ela_quente() {
        let sys = tempfile::tempdir().unwrap();
        hardware::sysfs_de_teste::montar(sys.path(), 50);
        let vs = hardware::ventoinhas(sys.path());
        let cfg = Config::default();
        let mut retrato = Retrato::default();
        let mut s = sopro::Sopro::default();
        // Vinha do modo máximo: fria, cai ao mínimo (primeira decisão, sem memória).
        vs[0].definir_piso(6156).unwrap();
        soprar_pela_curva(&vs[0], &mut s, 50.0, 2.0, &cfg, &mut retrato);
        assert_eq!(vs[0].piso().unwrap(), 2000);
        // Carga longa: chega ao máximo.
        for _ in 0..30 {
            soprar_pela_curva(&vs[0], &mut s, 90.0, 2.0, &cfg, &mut retrato);
        }
        assert_eq!(vs[0].piso().unwrap(), 6156);
        // Sem sensor: máximo.
        vs[0].definir_piso(2000).unwrap();
        let mut s = sopro::Sopro::default();
        soprar_pela_curva(&vs[0], &mut s, f64::INFINITY, 2.0, &cfg, &mut retrato);
        assert_eq!(vs[0].piso().unwrap(), 6156);
        assert_eq!(retrato.falhas_de_leitura, 0);
    }

    #[test]
    fn desinstalar_devolve_a_fabrica_e_apaga_o_estado() {
        let sys = tempfile::tempdir().unwrap();
        let est = tempfile::tempdir().unwrap();
        hardware::sysfs_de_teste::montar(sys.path(), 70);
        let vs = hardware::ventoinhas(sys.path());
        let mut retrato = Retrato::default();
        for v in &vs {
            cuidar_da_ventoinha(v, &mut retrato);
        }
        assert_eq!(vs[0].piso().unwrap(), 6156);
        let f = Fabrica {
            pl1_uw: Some(100_000_000),
            pisos: vec![Piso {
                ventoinha: "1".into(),
                rpm: 2000,
            }],
            tcc_offset_c: None,
            pl2_uw: Some(125_000_000),
        };
        fabrica::guardar_se_faltar(est.path(), &f).unwrap();
        let toml = est.path().join("t.toml");
        std::fs::write(
            &toml,
            format!(
                "sysfs = {:?}\nestado = {:?}\n",
                sys.path().display().to_string(),
                est.path().display().to_string()
            ),
        )
        .unwrap();
        Rapl::achar(sys.path())
            .unwrap()
            .definir_pl2_uw(40_000_000)
            .unwrap();
        devolver_a_fabrica(&toml).unwrap();
        assert_eq!(
            Rapl::achar(sys.path()).unwrap().pl1_uw().unwrap(),
            100_000_000
        );
        assert_eq!(
            Rapl::achar(sys.path()).unwrap().pl2_uw().unwrap(),
            125_000_000
        );
        assert_eq!(vs[0].piso().unwrap(), 2000);
        assert_eq!(vs[1].piso().unwrap(), 5700, "sem piso guardado, fica");
        assert_eq!(fabrica::ler(est.path()).unwrap(), None);
    }

    #[test]
    fn metrics_e_saude_por_http() {
        let ouvinte = TcpListener::bind("127.0.0.1:0").unwrap();
        let endereco = ouvinte.local_addr().unwrap();
        let estado = Arc::new(Mutex::new(Estado {
            retrato: Retrato {
                temperatura_c: Some(81.0),
                ..Retrato::default()
            },
            ultima_leitura: Some(Instant::now()),
            cfg: Config::default(),
            em_vigor: toml::Table::new(),
            historia: painel::Historia::default(),
        }));
        let e2 = Arc::clone(&estado);
        std::thread::spawn(move || {
            servir(
                &ouvinte,
                &e2,
                Duration::from_secs(6),
                Path::new("/nao/existe.toml"),
            );
        });
        let pedir = |caminho: &str| {
            use std::io::Read;
            let mut c = TcpStream::connect(endereco).unwrap();
            write!(c, "GET {caminho} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let mut s = String::new();
            c.read_to_string(&mut s).unwrap();
            s
        };
        let m = pedir("/metrics");
        assert!(m.starts_with("HTTP/1.1 200"));
        assert!(m.contains("termostato_temperatura_celsius 81"));
        assert!(pedir("/saude").starts_with("HTTP/1.1 200"));
        estado.lock().unwrap().ultima_leitura = None;
        assert!(pedir("/saude").starts_with("HTTP/1.1 503"));
        assert!(pedir("/outra").starts_with("HTTP/1.1 404"));
        let api = pedir("/api/estado");
        assert!(api.starts_with("HTTP/1.1 200"), "{api}");
        assert!(api.contains("\"temperatura\":81.0"));
        assert!(
            api.contains("\"pode_ajustar\":false"),
            "sem login da tailnet, só mostra"
        );
        assert!(pedir("/").contains("text/html"));
        let icone = pedir("/favicon.svg");
        assert!(icone.starts_with("HTTP/1.1 200"), "{icone}");
        assert!(icone.contains("Content-Type: image/svg+xml"));
        assert!(pedir("/favicon.ico").starts_with("HTTP/1.1 404"));
    }
}
